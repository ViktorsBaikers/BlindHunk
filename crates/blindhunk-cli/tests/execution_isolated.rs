#![cfg(target_os = "linux")]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

mod support;

use support::{root, sh_script as script};

use blindhunk_cli::cli::{Cli, CliError, ErrorCode};
use blindhunk_cli::fixture::{self, FixtureSource};
use blindhunk_cli::prepare;
use blindhunk_cli::runtime::{self, Runtime, python::Python, typescript::Typescript};
use blindhunk_core::report::{
    CapStatus, CheckStatus, ErrorClass, Observation, RefusalCode, Report, RuntimeKind, Stage,
    TrustTier,
};
use blindhunk_repo::store::Location;
use blindhunk_runner::oci::{PREPARED_STAMP, images};
use blindhunk_runner::outcome::ISOLATED_NOTE;
use clap::Parser;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const REMEDY: &str = "blindhunk demo prepare --runtime python --apply";
const DOCKER_STEP: &str = "install or start Docker so that docker version succeeds, then run ";
const FETCH: &str = include_str!("fixtures/python/fetch/test_fetch.py");

/// The home the `prepare-isolated-home` action provisions.
fn prepared_home() -> PathBuf {
    let home = root().join("target/bh-isolated-home");
    for runtime in ["python", "typescript"] {
        let dir = home.join("cache/deps").join(runtime);
        let stamped = fs::read_dir(&dir).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|e| e.path().join(PREPARED_STAMP).is_file())
        });
        assert!(
            stamped,
            "run prepare-isolated-home first: {}",
            dir.display()
        );
    }
    home
}

fn docker_gate() -> bool {
    let up = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !up {
        assert!(
            std::env::var_os("BLINDHUNK_REQUIRE_DOCKER").is_none(),
            "docker is required but unavailable"
        );
        io::stderr()
            .write_all(b"NOT-RUN: docker unavailable: `docker version` failed\n")
            .unwrap();
    }
    up
}

/// What a run names when its cleanup calls, under load, overran their shared deadline.
const LATE: [&str; 2] = [
    "the cleanup deadline of a stopped run passed",
    "the output of docker ps was not read to its end in time",
];

fn cut(line: &str) -> bool {
    line.starts_with("warning: left behind: cannot remove ")
        && LATE.iter().any(|why| line.contains(why))
}

/// A run that says its deadline cut a removal passed by a tolerated outcome, even when the daemon
/// finished the removal before the test looks: told from its stderr, past libtest's capture.
fn finished(out: Output) -> Output {
    let err = text(&out.stderr);
    let late: Vec<&str> = err.lines().filter(|l| cut(l)).collect();
    if !late.is_empty() {
        let line = format!("TOLERATED: a cleanup overran and the run said so: {late:?}\n");
        io::stderr().write_all(line.as_bytes()).unwrap();
    }
    out
}

/// What the product puts before the words of a failed Docker call, besides the two that name a
/// container or a step of `prepare`.
const BEFORE_CALL: [&str; 10] = [
    "cannot prepare the container",
    "cannot copy the inputs",
    "cannot start docker exec",
    "cannot read docker exec",
    "cannot wait for docker exec",
    "collection failed",
    "isolated cap attribution failed",
    "docker inspect",
    "python runner unavailable",
    "typescript runner unavailable",
];

/// Whether `reason` is, as a whole, the product's words for Docker calls that got no answer in
/// their 30 s.
fn stalled(reason: &str) -> bool {
    let mut parts = reason.trim_end().split("; the run had failed: ");
    parts.all(|mut part| {
        while let Some((head, rest)) = part.split_once(": ") {
            let known = BEFORE_CALL.contains(&head)
                || head.starts_with("cannot remove ")
                || head.starts_with("prepare failed at step ");
            if !known {
                return false;
            }
            part = rest;
        }
        part.strip_prefix("docker ")
            .and_then(|call| call.strip_suffix(" ran past 30 s"))
            .is_some_and(|call| !call.is_empty() && call.bytes().all(|b| b.is_ascii_lowercase()))
    })
}

/// A cell that the runner itself failed, not the code under test.
fn broke(obs: &Observation) -> bool {
    matches!(
        obs.error_class,
        Some(ErrorClass::RunnerUnavailable | ErrorClass::Internal)
    )
}

/// The reason of a run that a stalled Docker call ended. Each `error:` line and each cell without
/// a verdict (it has an error class) must name one. The pass or fail of a cell that has a verdict
/// is not looked at here.
fn stalled_run(out: &Output) -> Option<String> {
    let err = text(&out.stderr);
    let report = serde_json::from_slice::<Report>(&out.stdout).ok();
    let cells = report
        .iter()
        .flat_map(|r| &r.observations)
        .filter(|o| o.error_class.is_some())
        .map(|o| o.remedy.as_deref().unwrap_or_default());
    let reasons: Vec<&str> = err
        .lines()
        .filter_map(|l| l.strip_prefix("error: "))
        .chain(cells)
        .collect();
    let all = reasons.iter().all(|r| stalled(r));
    reasons.first().filter(|_| all).map(|r| (*r).to_owned())
}

/// Runs `step` until no stalled Docker call ends it, 3 attempts at most. A tolerated attempt is
/// told past libtest's capture: such a pass must not look like a first one.
fn past_stalls<T>(step: impl FnMut() -> Result<T, String>) -> T {
    past_stalls_to(&mut io::stderr(), step)
}

fn past_stalls_to<T>(told: &mut dyn Write, mut step: impl FnMut() -> Result<T, String>) -> T {
    for attempt in 1..=3 {
        match step() {
            Ok(done) => return done,
            Err(reason) => {
                let line = format!("TOLERATED: Docker stall, attempt {attempt} of 3: {reason}\n");
                told.write_all(line.as_bytes()).unwrap();
            }
        }
    }
    panic!("a Docker call stalled in all 3 attempts");
}

/// `step` of the adapter `rt`, past stalls. An adapter keeps its first discovery, so a stalled
/// attempt is followed by one of a new adapter.
fn observe<R: Runtime>(
    rt: &mut R,
    new: &impl Fn() -> R,
    step: impl Fn(&R) -> Observation,
) -> Observation {
    past_stalls(|| {
        // The scratch directory of an adapter of this process is in the system's temporary one.
        let temp = std::env::temp_dir();
        let before = bh_work(&temp);
        let obs = step(rt);
        match obs.remedy.as_deref().filter(|r| broke(&obs) && stalled(r)) {
            Some(reason) => {
                let mut said = reason.to_owned();
                for risk in rt.execution().iter().flat_map(|e| &e.residual_risks) {
                    said = said + "\n" + risk;
                }
                let mut scratch = bh_work(&temp);
                scratch.retain(|name| !before.contains(name));
                assert_named(std::process::id(), &scratch, &said);
                *rt = new();
                Err(reason.to_owned())
            }
            None => Ok(obs),
        }
    })
}

#[test]
fn only_a_stalled_docker_call_is_tolerated() {
    let rm = "cannot remove the container bh-run-612bb8fed69dc6ee: docker rm ran past 30 s";
    let run = |stderr: String| Output {
        status: ExitStatus::from_raw(2 << 8),
        stdout: Vec::new(),
        stderr: stderr.into_bytes(),
    };
    let left = format!("warning: left behind: {rm}\n");
    let npm = format!("error: prepare failed at step 2/3 (npm ci): {rm}\n");
    for err in [
        format!("{left}{npm}remedy: fix what is named above\n"),
        format!("{left}error: python runner unavailable: {rm}\n"),
    ] {
        assert!(stalled_run(&run(err.clone())).is_some(), "{err}");
    }
    let twice =
        format!("{rm}; the run had failed: cannot copy the inputs: docker cp ran past 30 s");
    assert!(stalled(&twice), "{twice}");
    let after_a_failure =
        format!("{rm}; the run had failed: cannot copy the inputs: exit 1: no space");
    assert!(!stalled(&after_a_failure), "{after_a_failure}");
    for other in [
        "the cleanup deadline of a stopped run passed",
        "the df calls ran past their shared 30 s",
        "docker rm ran past 1 s",
        "docker rm ran past 30 s and npm ci failed",
        "docker removal of container 137692a7c8ed is already in progress",
        "npm error code EINTEGRITY",
        "npm ci failed; docker rm ran past 30 s",
        "prepare failed at step 2/3 (npm ci): npm ci failed: docker rm ran past 30 s",
    ] {
        assert!(!stalled(other), "{other}");
        let beside = format!("{npm}error: {other}\n");
        assert_eq!(stalled_run(&run(beside.clone())), None, "{beside}");
    }
    assert_eq!(stalled_run(&run(left)), None, "no reason is named");

    // The cells of a report: one without a verdict for another reason is tolerated by no stall.
    let tmp = tempfile::tempdir().unwrap();
    let args = ["demo", "--format", "json"];
    let demo = blindhunk(tmp.path(), &tmp.path().join("home"), &args);
    let demo = { demo }.output().unwrap();
    let mut report: serde_json::Value = serde_json::from_slice(&demo.stdout).unwrap();
    let with = |report: &serde_json::Value| Output {
        stdout: serde_json::to_vec(report).unwrap(),
        ..run(npm.clone())
    };
    assert!(stalled_run(&with(&report)).is_some(), "{report}");
    let cell = |class: &str, remedy: &str| {
        let mut cell = report["observations"][0].clone();
        cell["error_class"] = class.into();
        cell["remedy"] = remedy.into();
        cell
    };
    let stuck = cell("runner_unavailable", rm);
    let other = cell("dependency", "install it");
    report["observations"][0] = stuck;
    assert!(stalled_run(&with(&report)).is_some(), "{report}");
    report["observations"][1] = other;
    assert_eq!(stalled_run(&with(&report)), None, "{report}");
}

#[test]
fn a_stalled_step_is_tried_three_times_at_most() {
    let (mut told, mut calls) = (Vec::new(), 0);
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        past_stalls_to::<()>(&mut told, || {
            calls += 1;
            Err("docker rm ran past 30 s".to_owned())
        })
    }));
    assert!(ended.is_err());
    assert_eq!(calls, 3);
    assert_eq!(text(&told).matches("TOLERATED").count(), 3);
    let second = past_stalls_to(&mut told, || {
        calls += 1;
        (calls == 5).then_some(calls).ok_or_else(String::new)
    });
    assert_eq!(second, 5);
}

fn blindhunk(tmp: &Path, home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .env("TMPDIR", tmp)
        .env("BLINDHUNK_HOME", home);
    cmd
}

fn run(tmp: &Path, home: &Path, args: &[&str]) -> Output {
    let out = blindhunk(tmp, home, args).output();
    finished(out.expect("spawn blindhunk"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn report(out: &Output, code: i32) -> Report {
    assert_eq!(out.status.code(), Some(code), "{}", text(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn bh_work(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("bh-work-"))
        .collect()
}

/// The containers the blindhunk process `pid` still owns: other tests run theirs alongside.
fn owned_by(pid: u32) -> Vec<String> {
    let format = "{{.ID}} {{.Label \"blindhunk.owner\"}}";
    let out = Command::new("docker")
        .args(["ps", "-a", "--filter", "label=blindhunk.run", "--format"])
        .arg(format)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
        .lines()
        .filter(|line| {
            line.split_once(' ')
                .is_some_and(|(_, owner)| owner.starts_with(&format!("{pid}-")))
        })
        .map(str::to_owned)
        .collect()
}

fn docker(args: &[&str]) -> Output {
    Command::new("docker").args(args).output().unwrap()
}

fn said(out: &Output) -> String {
    text(&out.stderr) + &text(&out.stdout)
}

/// A stalled attempt may leave something behind, but nothing that its output does not name.
fn assert_named(pid: u32, scratch: &[String], said: &str) {
    // The product names a container by its name, not by its ID.
    let name = |line: &String| {
        let id = line.split(' ').next().unwrap_or_default();
        let out = docker(&["inspect", "--format", "{{.Name}}", id]);
        let name = text(&out.stdout).trim().trim_start_matches('/').to_owned();
        out.status.success().then_some(name)
    };
    // One that is gone before it is looked at was not left.
    let containers = owned_by(pid).iter().filter_map(name).collect::<Vec<_>>();
    for left in containers.iter().chain(scratch) {
        assert!(said.contains(left), "left and not named: {left}\n{said}");
    }
}

/// Runs to the end and asserts that nothing of the run is left.
fn run_clean(tmp: &Path, home: &Path, args: &[&str]) -> Output {
    clean(tmp, &mut blindhunk(tmp, home, args)).unwrap()
}

/// `Err` is the stalled Docker call that ended the run; what that run left, it has to name.
fn clean(tmp: &Path, command: &mut Command) -> Result<Output, String> {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let out = finished(child.wait_with_output().unwrap());
    if let Some(reason) = stalled_run(&out) {
        assert_named(pid, &bh_work(tmp), &said(&out));
        return Err(reason);
    }
    assert_eq!(owned_by(pid), Vec::<String>::new(), "{}", text(&out.stderr));
    assert_eq!(bh_work(tmp), Vec::<String>::new());
    Ok(out)
}

fn lockfile(runtime: &str) -> PathBuf {
    let name = match runtime {
        "python" => "requirements-dev.txt",
        _ => "package-lock.json",
    };
    root().join("fixtures/retry").join(runtime).join(name)
}

/// `<cache>/deps/<runtime>/<key>` for the checked-in lockfile.
fn deps_of(cache: &Path, runtime: &str) -> PathBuf {
    let (kind, image) = match runtime {
        "python" => (prepare::Runtime::Python, images::PYTHON.reference),
        _ => (prepare::Runtime::Typescript, images::NODE.reference),
    };
    let key = prepare::deps_key(image, &fs::read(lockfile(runtime)).unwrap());
    prepare::deps_dir(cache, kind, &key)
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|d| {
            d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn assert_refused(report: &Report, remedy: &str) {
    assert_eq!(report.run.trust_tier, TrustTier::Isolated);
    assert_eq!(report.run.containment_note, ISOLATED_NOTE);
    let execution = report.run.execution.as_ref().expect("run.execution");
    assert_eq!(execution.tier, TrustTier::Isolated);
    let refusals: Vec<_> = execution
        .refusals
        .iter()
        .map(|r| (r.code, r.remedy.as_str()))
        .collect();
    assert_eq!(refusals, [(RefusalCode::IsolationUnavailable, remedy)]);
    assert!(!report.observations.is_empty());
    for obs in &report.observations {
        assert_eq!(obs.status, CheckStatus::Inconclusive, "{}", obs.check_id);
        assert_eq!(obs.error_class, Some(ErrorClass::Refused));
        assert_eq!(obs.remedy.as_deref(), Some(remedy));
        assert!(obs.argv.is_empty(), "nothing may run: {:?}", obs.argv);
    }
}

const JSON: [&str; 6] = [
    "demo",
    "--runtime",
    "python",
    "--tier",
    "isolated",
    "--json",
];
const PLAIN: [&str; 5] = ["demo", "--runtime", "python", "--tier", "isolated"];

/// The stderr line names the program as it was called; the report keeps `blindhunk`.
fn refused_line(remedy: &str) -> String {
    let program = format!("{} demo", env!("CARGO_BIN_EXE_blindhunk"));
    let remedy = remedy.replacen("blindhunk demo", &program, 1);
    format!("refused: isolation_unavailable: {remedy}\n")
}

#[test]
fn isolated_demo_refuses_without_prepared_deps() {
    if !docker_gate() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let parsed = report(&run_clean(tmp.path(), home.path(), &JSON), 2);
    assert_refused(&parsed, REMEDY);
    let check = parsed.run.execution.unwrap().capability_check.unwrap();
    let failed: Vec<_> = check.checks.iter().filter(|c| !c.ok).collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].name, "deps");
    let out = run_clean(tmp.path(), home.path(), &PLAIN);
    assert_eq!(out.status.code(), Some(2));
    let line = refused_line(REMEDY);
    assert!(text(&out.stderr).contains(&line), "{}", text(&out.stderr));
    assert!(
        !home.path().join("cache").exists(),
        "a demo prepares nothing"
    );

    let out = run_clean(
        tmp.path(),
        home.path(),
        &[
            "demo",
            "--runtime",
            "typescript",
            "--tier",
            "isolated",
            "--json",
        ],
    );
    assert_refused(
        &report(&out, 2),
        "blindhunk demo prepare --runtime typescript --apply",
    );

    // A stamp left for another image or lockfile does not count.
    let deps = deps_of(&home.path().join("cache"), "python");
    fs::create_dir_all(&deps).unwrap();
    fs::write(deps.join(PREPARED_STAMP), "another image\n0000\n").unwrap();
    assert_refused(
        &report(&run_clean(tmp.path(), home.path(), &JSON), 2),
        REMEDY,
    );
}

#[test]
fn isolated_demo_refuses_without_docker_or_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let log = bin.path().join("log");
    let empty = tempfile::tempdir().unwrap();
    let dead = tempfile::tempdir().unwrap();
    script(
        dead.path(),
        "docker",
        &format!(
            "echo \"$1\" >> {}\necho 'Cannot connect to the Docker daemon' >&2\nexit 1",
            log.display()
        ),
    );
    let remedy = format!("{DOCKER_STEP}{REMEDY}");
    for path in [empty.path(), dead.path()] {
        let out = blindhunk(tmp.path(), home.path(), &JSON)
            .env("PATH", path)
            .output()
            .unwrap();
        assert_refused(&report(&out, 2), &remedy);
        let out = blindhunk(tmp.path(), home.path(), &PLAIN)
            .env("PATH", path)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        let line = refused_line(&remedy);
        assert!(text(&out.stderr).contains(&line), "{}", text(&out.stderr));
        assert_eq!(bh_work(tmp.path()), Vec::<String>::new());
    }
    let calls = fs::read_to_string(&log).unwrap();
    assert!(calls.lines().all(|call| call == "version"), "{calls}");
}

#[test]
fn prepare_preview_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let bin = tempfile::tempdir().unwrap();
    let log = bin.path().join("log");
    script(
        bin.path(),
        "docker",
        &format!("echo \"$@\" >> {}", log.display()),
    );
    for (runtime, image, install) in [
        (
            "python",
            images::PYTHON.reference,
            "/deps/venv/bin/python -I -m pip install --require-hashes --only-binary=:all: --no-deps --no-cache-dir -r /lock/requirements-dev.txt",
        ),
        (
            "typescript",
            images::NODE.reference,
            "npm ci --ignore-scripts --no-audit --no-fund",
        ),
    ] {
        for extra in [&[][..], &["--offline"][..]] {
            let mut args = vec!["demo", "prepare", "--runtime", runtime];
            args.extend_from_slice(extra);
            let out = blindhunk(tmp.path(), &home, &args)
                .env("PATH", bin.path())
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
            let shown = text(&out.stdout);
            println!("{shown}");
            let lock = lockfile(runtime);
            let digest = blake3::hash(&fs::read(&lock).unwrap()).to_hex();
            let target = deps_of(&home.join("cache"), runtime);
            for part in [
                image,
                &lock.display().to_string(),
                digest.as_str(),
                &target.display().to_string(),
                install,
                "nothing changed",
            ] {
                assert!(shown.contains(part), "missing {part}:\n{shown}");
            }
        }
    }
    let args = [
        "demo",
        "prepare",
        "--runtime",
        "python",
        "--apply",
        "--offline",
    ];
    let out = blindhunk(tmp.path(), &home, &args)
        .env("PATH", bin.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
    let e = Cli::try_parse_from(["blindhunk"].iter().chain(&args)).unwrap_err();
    assert_eq!(
        CliError::from_clap(&e).code,
        ErrorCode::ConflictingArguments
    );
    assert!(!log.exists(), "{:?}", fs::read_to_string(&log));
    assert!(!home.exists(), "a preview writes nothing");
}

const APPLY: [&str; 5] = ["demo", "prepare", "--runtime", "python", "--apply"];

#[test]
fn prepare_apply_pulls_a_missing_image_for_stamped_deps() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let deps = deps_of(&home.join("cache"), "python");
    fs::create_dir_all(&deps).unwrap();
    let image = images::PYTHON.reference;
    let lock = blake3::hash(&fs::read(lockfile("python")).unwrap()).to_hex();
    fs::write(deps.join(PREPARED_STAMP), format!("{image}\n{lock}\n")).unwrap();
    let bin = tempfile::tempdir().unwrap();
    let log = bin.path().join("log");
    let body = format!(
        "echo \"$@\" >> {}\ncase \"$1\" in image) exit 1;; esac",
        log.display()
    );
    script(bin.path(), "docker", &body);
    let out = blindhunk(tmp.path(), &home, &APPLY)
        .env("PATH", bin.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        format!("image inspect --format {{{{.Id}}}} {image}\npull --quiet {image}\n")
    );
    assert!(
        text(&out.stderr).contains("prepare: step 1/1: check or pull the image\n"),
        "{}",
        text(&out.stderr)
    );

    script(
        bin.path(),
        "docker",
        "case \"$1\" in image) exit 1;; pull) echo gone >&2; exit 1;; esac",
    );
    let out = blindhunk(tmp.path(), &home, &APPLY)
        .env("PATH", bin.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr)
            .contains("prepare failed at step 1/1 (check or pull the image): cannot pull"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn prepare_apply_refuses_a_file_at_the_target_before_any_download() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let deps = deps_of(&home.join("cache"), "python");
    fs::create_dir_all(deps.parent().unwrap()).unwrap();
    fs::write(&deps, "mine").unwrap();
    let bin = tempfile::tempdir().unwrap();
    let log = bin.path().join("log");
    script(
        bin.path(),
        "docker",
        &format!("echo \"$@\" >> {}", log.display()),
    );
    let out = blindhunk(tmp.path(), &home, &APPLY)
        .env("PATH", bin.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    let want = format!("{} is not a directory", deps.display());
    assert!(text(&out.stderr).contains(&want), "{}", text(&out.stderr));
    assert!(!log.exists(), "{:?}", fs::read_to_string(&log));
    assert_eq!(fs::read_to_string(&deps).unwrap(), "mine");
}

#[test]
fn prepare_apply_refuses_a_lock_entry_without_integrity() {
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("package.json"), "{}").unwrap();
    let lock = serde_json::json!({"lockfileVersion": 3, "packages": {
        "": {},
        "node_modules/linked": {"link": true, "resolved": "packages/linked"},
        "node_modules/bare": {"version": "1.0.0"},
    }});
    fs::write(source.path().join("package-lock.json"), lock.to_string()).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let location = Location {
        data: tmp.path().join("data"),
        cache: tmp.path().join("cache"),
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let runtime = prepare::Runtime::Typescript;
    let code = prepare::apply(runtime, source.path(), &location, &mut out, &mut err);
    assert_eq!(code, 2, "{}", text(&out));
    assert!(
        text(&err).contains("`node_modules/bare` has no integrity"),
        "{}",
        text(&err)
    );
    assert!(!text(&err).contains("step"), "{}", text(&err));
    assert!(!location.cache.exists() && !location.data.exists());
}

/// Directories 0755 and files 0644, symlinks left alone.
fn assert_modes(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_symlink() {
            continue;
        }
        let mode = entry.metadata().unwrap().permissions().mode() & 0o7777;
        if kind.is_dir() {
            assert_eq!(mode, 0o755, "{}", entry.path().display());
            assert_modes(&entry.path());
        } else {
            assert_eq!(mode, 0o644, "{}", entry.path().display());
        }
    }
}

const WHEELS: [&str; 2] = [
    "bhone-1.0.0-py3-none-any.whl",
    "bhtwo-1.0.0-py3-none-any.whl",
];
const TARBALL: &str = "bh-dep-1.0.0.tgz";

/// Writes the wheels and the npm tarball of these tests to `argv[1]` and prints their hashes.
const PACKAGES: &str = r#"
import base64, hashlib, io, json, pathlib, sys, tarfile, zipfile
out, hashes = pathlib.Path(sys.argv[1]), {}
for name in ("bhone", "bhtwo"):
    data, info = io.BytesIO(), name + "-1.0.0.dist-info/"
    with zipfile.ZipFile(data, "w") as z:
        z.writestr(name + ".py", "")
        z.writestr(info + "METADATA", "Metadata-Version: 2.1\nName: " + name + "\nVersion: 1.0.0\n")
        z.writestr(info + "WHEEL", "Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n")
        z.writestr(info + "RECORD", "")
    file = name + "-1.0.0-py3-none-any.whl"
    (out / file).write_bytes(data.getvalue())
    hashes[file] = "sha256:" + hashlib.sha256(data.getvalue()).hexdigest()
data = io.BytesIO()
package = {"name": "bh-dep", "version": "1.0.0", "scripts": {"install": "touch install-ran"}}
with tarfile.open(fileobj=data, mode="w:gz") as tar:
    for name, body in (("package.json", json.dumps(package).encode()), ("index.js", b"")):
        entry = tarfile.TarInfo("package/" + name)
        entry.size = len(body)
        tar.addfile(entry, io.BytesIO(body))
(out / "bh-dep-1.0.0.tgz").write_bytes(data.getvalue())
hashes["bh-dep-1.0.0.tgz"] = "sha512-" + base64.b64encode(hashlib.sha512(data.getvalue()).digest()).decode()
print(json.dumps(hashes))
"#;

struct Packages {
    files: BTreeMap<String, Vec<u8>>,
    hashes: BTreeMap<String, String>,
}

fn packages() -> Packages {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new("python3")
        .args(["-I", "-c", PACKAGES])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let hashes: BTreeMap<String, String> = serde_json::from_slice(&out.stdout).unwrap();
    let files = hashes
        .keys()
        .map(|name| (format!("/{name}"), fs::read(dir.path().join(name)).unwrap()))
        .collect();
    Packages { files, hashes }
}

/// The only registry these preparations know: an HTTP server on the Docker bridge gateway, which
/// their containers reach by address. Returns its URL and the paths asked of it.
fn registry(files: BTreeMap<String, Vec<u8>>) -> (String, Arc<Mutex<Vec<String>>>) {
    let format = "{{(index .IPAM.Config 0).Gateway}}";
    let out = Command::new("docker")
        .args(["network", "inspect", "bridge", "--format", format])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let socket = TcpListener::bind((text(&out.stdout).trim(), 0)).unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let (files, seen) = (Arc::new(files), asked.clone());
    std::thread::spawn(move || {
        for mut stream in socket.incoming().flatten() {
            let (files, seen) = (files.clone(), seen.clone());
            std::thread::spawn(move || {
                let mut lines = BufReader::new(&stream).lines().map_while(io::Result::ok);
                let request = lines.next().unwrap_or_default();
                let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                lines.find(String::is_empty);
                let (status, body) = files
                    .get(&path)
                    .map_or(("404 Not Found", &[][..]), |body| ("200 OK", &body[..]));
                seen.lock().unwrap().push(path);
                let length = body.len();
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream
                    .write_all(head.as_bytes())
                    .and_then(|()| stream.write_all(body));
            });
        }
    });
    (url, asked)
}

/// The same packages, each served with one byte more than its pinned hash covers.
fn tampered(packages: &Packages) -> BTreeMap<String, Vec<u8>> {
    let mut files = packages.files.clone();
    files.values_mut().for_each(|body| body.push(0));
    files
}

fn requirements(source: &Path, url: &str, packages: &Packages) {
    let lines: String = WHEELS
        .iter()
        .map(|file| {
            let name = file.split('-').next().unwrap();
            format!("{name} @ {url}/{file} --hash={}\n", packages.hashes[*file])
        })
        .collect();
    fs::write(source.join("requirements-dev.txt"), lines).unwrap();
}

/// A root package with a `postinstall`, depending on one with an `install` script of its own.
fn npm_project(source: &Path, url: &str, packages: &Packages) {
    let dependencies = serde_json::json!({"bh-dep": "1.0.0"});
    let package = serde_json::json!({
        "name": "bh-root", "version": "1.0.0", "dependencies": dependencies,
        "scripts": {"postinstall": "touch postinstall-ran"},
    });
    let lock = serde_json::json!({
        "name": "bh-root", "version": "1.0.0", "lockfileVersion": 3, "requires": true,
        "packages": {
            "": {"name": "bh-root", "version": "1.0.0", "dependencies": dependencies},
            "node_modules/bh-dep": {
                "version": "1.0.0",
                "resolved": format!("{url}/{TARBALL}"),
                "integrity": packages.hashes[TARBALL],
                "hasInstallScript": true,
            },
        },
    });
    fs::write(source.join("package.json"), package.to_string()).unwrap();
    fs::write(source.join("package-lock.json"), lock.to_string()).unwrap();
}

/// The pinned image is here already, so a preparation has nothing to pull.
fn assert_pulled(image: &str) {
    let out = Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Id}}", image])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "run pull-pinned-images first: {image}"
    );
}

const CHILD_SOURCE: &str = "BLINDHUNK_TEST_PREPARE_SOURCE";
const CHILD_RUNTIME: &str = "BLINDHUNK_TEST_PREPARE_RUNTIME";

/// `prepare --apply` of a test's own lockfile as a process of its own: the CLI reads only the
/// checkout's. Does nothing unless `applying` started it.
#[test]
fn prepare_apply_child_process() {
    let Some(source) = std::env::var_os(CHILD_SOURCE) else {
        return;
    };
    let runtime = match std::env::var(CHILD_RUNTIME).as_deref() {
        Ok("python") => prepare::Runtime::Python,
        _ => prepare::Runtime::Typescript,
    };
    let location = Location::from_env().unwrap();
    let (mut out, mut err) = (io::stdout(), io::stderr());
    let code = prepare::apply(runtime, Path::new(&source), &location, &mut out, &mut err);
    std::process::exit(code.into());
}

fn applying(tmp: &Path, home: &Path, runtime: &str, source: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "prepare_apply_child_process", "--nocapture"])
        .env("TMPDIR", tmp)
        .env("BLINDHUNK_HOME", home)
        .env(CHILD_SOURCE, source)
        .env(CHILD_RUNTIME, runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Whether process `pid` has `path` open.
fn has_open(pid: u32, path: &Path) -> bool {
    fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
        fds.flatten()
            .any(|fd| fs::read_link(fd.path()).is_ok_and(|to| to == path))
    })
}

/// The names `pip list` shows in the venv of `deps`, without pip itself.
fn pip_list(deps: &Path) -> BTreeSet<String> {
    let mount = format!("type=bind,src={},dst=/deps,readonly", deps.display());
    let out = Command::new("docker")
        .args(["run", "--rm", "--network", "none", "--pull", "never"])
        .args(["--label", "blindhunk.test=slice007", "--mount", &mount])
        .arg(images::PYTHON.reference)
        .args(["/deps/venv/bin/python", "-I", "-m", "pip", "list"])
        .args(["--format=freeze", "--disable-pip-version-check"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    println!("pip list:\n{}", text(&out.stdout));
    text(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once("=="))
        .map(|(name, _)| name.to_ascii_lowercase())
        .filter(|name| name != "pip")
        .collect()
}

/// The `node_modules/...` path of every package installed under `dir`.
fn node_packages(dir: &Path) -> BTreeSet<String> {
    let modules = dir.join("node_modules");
    let mut found = BTreeSet::new();
    for name in entries(&modules) {
        if name.starts_with('.') {
            continue;
        }
        let names = if name.starts_with('@') {
            let scoped = entries(&modules.join(&name));
            scoped.iter().map(|n| format!("{name}/{n}")).collect()
        } else {
            vec![name]
        };
        for name in names {
            let path = format!("node_modules/{name}");
            let nested = node_packages(&dir.join(&path));
            found.extend(nested.into_iter().map(|n| format!("{path}/{n}")));
            found.insert(path);
        }
    }
    found
}

#[test]
fn prepared_home_holds_exactly_the_locked_packages() {
    if !docker_gate() {
        return;
    }
    let cache = prepared_home().join("cache");
    let want = ["iniconfig", "packaging", "pluggy", "pygments", "pytest"];
    let python = pip_list(&deps_of(&cache, "python"));
    assert_eq!(python, want.map(String::from).into());

    let lock: serde_json::Value =
        serde_json::from_slice(&fs::read(lockfile("typescript")).unwrap()).unwrap();
    let cpu = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    // What this platform takes of the lockfile: the image is glibc Linux.
    let takes = |entry: &serde_json::Value| {
        [("os", "linux"), ("cpu", cpu), ("libc", "glibc")]
            .iter()
            .all(|(key, ours)| {
                let listed = entry[*key].as_array();
                listed.is_none_or(|values| values.iter().any(|v| v == ours))
            })
    };
    let want: BTreeSet<String> = lock["packages"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(path, entry)| !path.is_empty() && takes(entry))
        .map(|(path, _)| path.clone())
        .collect();
    assert!(want.contains("node_modules/vitest"), "{want:?}");
    let deps = deps_of(&cache, "typescript");
    assert!(deps.join("node_modules/vitest/vitest.mjs").is_file());
    assert_eq!(node_packages(&deps), want);
}

#[test]
fn prepare_apply_installs_only_hash_pinned_entries() {
    if !docker_gate() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();

    // An entry without a hash is refused before docker is asked anything.
    let source = tempfile::tempdir().unwrap();
    fs::write(
        source.path().join("requirements-dev.txt"),
        "pytest==9.2.0\n",
    )
    .unwrap();
    let unhashed = Location {
        data: tmp.path().join("u/data"),
        cache: tmp.path().join("u/cache"),
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let runtime = prepare::Runtime::Python;
    let code = prepare::apply(runtime, source.path(), &unhashed, &mut out, &mut err);
    assert_eq!(code, 2);
    assert!(text(&err).contains("--hash="), "{}", text(&err));
    assert!(!text(&err).contains("step"), "{}", text(&err));
    assert!(!tmp.path().join("u").exists());

    // A step that fails names itself and leaves nothing that could pass as prepared.
    let bin = tempfile::tempdir().unwrap();
    script(
        bin.path(),
        "docker",
        "case \"$1\" in version) echo 29.0.0;; image) echo id;; create) echo boom >&2; exit 1;; esac",
    );
    let failing = tmp.path().join("f");
    let out = blindhunk(
        tmp.path(),
        &failing,
        &["demo", "prepare", "--runtime", "python", "--apply"],
    )
    .env("PATH", bin.path())
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("step 2/4 (create the venv)"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(entries(&failing.join("cache/deps/python")), [".lock"]);
    assert_eq!(bh_work(tmp.path()), Vec::<String>::new());

    // A lockfile over a crashed prepare's leftovers and a wrong stamp, twice at once.
    assert_pulled(images::PYTHON.reference);
    let packages = packages();
    let (tmp, lock, asked, both) = past_stalls(|| {
        let (url, asked) = registry(packages.files.clone());
        let source = tempfile::tempdir().unwrap();
        requirements(source.path(), &url, &packages);
        let lock = fs::read(source.path().join("requirements-dev.txt")).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let key = prepare::deps_key(images::PYTHON.reference, &lock);
        let deps = prepare::deps_dir(&home.join("cache"), prepare::Runtime::Python, &key);
        let parent = deps.parent().unwrap();
        fs::create_dir_all(parent.join(".tmp-crashed/venv")).unwrap();
        fs::create_dir_all(&deps).unwrap();
        fs::write(deps.join(PREPARED_STAMP), "another image\n0000\n").unwrap();
        // Held until both wait for it, so the second cannot merely start after the first has ended.
        let held = fs::File::create(parent.join(".lock")).unwrap();
        held.lock().unwrap();
        let lock_file = parent.join(".lock").canonicalize().unwrap();
        let mut children = [(), ()].map(|()| {
            applying(tmp.path(), &home, "python", source.path())
                .spawn()
                .unwrap()
        });
        let end = Instant::now() + Duration::from_secs(60);
        while !children.iter().all(|c| has_open(c.id(), &lock_file)) {
            if Instant::now() >= end {
                for child in &mut children {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                panic!("a preparation never reached its lock");
            }
            sleep(Duration::from_millis(20));
        }
        drop(held);
        let both = children.map(|child| {
            let pid = child.id();
            (pid, finished(child.wait_with_output().unwrap()))
        });
        let ended = |out: &Output| out.status.success() || stalled_run(out).is_some();
        if both.iter().all(|(_, out)| ended(out))
            && let Some(reason) = both.iter().find_map(|(_, out)| stalled_run(out))
        {
            // The two share `tmp`, so either may name what is left in it.
            let told: String = both.iter().map(|(_, out)| said(out)).collect();
            for (pid, _) in &both {
                assert_named(*pid, &bh_work(tmp.path()), &told);
            }
            return Err(reason);
        }
        for (pid, out) in &both {
            assert_eq!(
                owned_by(*pid),
                Vec::<String>::new(),
                "{}",
                text(&out.stderr)
            );
        }
        Ok((tmp, lock, asked, both.map(|(_, out)| out)))
    });
    let cache = tmp.path().join("home/cache");
    let key = prepare::deps_key(images::PYTHON.reference, &lock);
    let deps = prepare::deps_dir(&cache, prepare::Runtime::Python, &key);
    let parent = deps.parent().unwrap();
    for out in &both {
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    }
    let steps: Vec<String> = both.iter().map(|o| text(&o.stderr)).collect();
    assert_eq!(
        steps.iter().filter(|s| s.is_empty()).count(),
        1,
        "one builds, one waits: {steps:?}"
    );
    let built = steps.iter().find(|s| !s.is_empty()).unwrap();
    for n in 1..=4 {
        assert!(built.contains(&format!("prepare: step {n}/4: ")), "{built}");
    }
    assert_eq!(entries(parent), [".lock".to_owned(), key]);
    assert_eq!(
        fs::read_to_string(deps.join(PREPARED_STAMP)).unwrap(),
        format!(
            "{}\n{}\n",
            images::PYTHON.reference,
            blake3::hash(&lock).to_hex()
        )
    );
    assert_modes(&deps);
    assert_eq!(bh_work(tmp.path()), Vec::<String>::new());
    let mut asked = asked.lock().unwrap().clone();
    asked.sort();
    assert_eq!(asked, WHEELS.map(|file| format!("/{file}")));
    assert_eq!(pip_list(&deps), ["bhone", "bhtwo"].map(String::from).into());

    // Served bytes that do not match the pinned hash are not installed, and nothing is stamped.
    let (tmp, asked, out) = past_stalls(|| {
        let (url, asked) = registry(tampered(&packages));
        let source = tempfile::tempdir().unwrap();
        requirements(source.path(), &url, &packages);
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let mut command = applying(tmp.path(), &home, "python", source.path());
        let out = clean(tmp.path(), &mut command)?;
        Ok((tmp, asked, out))
    });
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("prepare failed at step 3/4") && err.contains("sha256"),
        "{err}"
    );
    assert!(!asked.lock().unwrap().is_empty());
    assert_eq!(
        entries(&tmp.path().join("home/cache/deps/python")),
        [".lock"]
    );
}

#[test]
fn prepare_typescript_apply_ignores_scripts() {
    if !docker_gate() {
        return;
    }
    assert_pulled(images::NODE.reference);
    let packages = packages();
    let source = tempfile::tempdir().unwrap();
    // From a fresh home and a fresh registry record on each attempt.
    let apply = |files: BTreeMap<String, Vec<u8>>| {
        past_stalls(|| {
            let (url, asked) = registry(files.clone());
            npm_project(source.path(), &url, &packages);
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            let mut command = applying(tmp.path(), &home, "typescript", source.path());
            let out = clean(tmp.path(), &mut command)?;
            Ok((tmp, home, asked, out))
        })
    };
    let (_tmp, home, asked, out) = apply(packages.files.clone());
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("prepare: step 2/3: npm ci"),
        "{}",
        text(&out.stderr)
    );
    let lock = fs::read(source.path().join("package-lock.json")).unwrap();
    let key = prepare::deps_key(images::NODE.reference, &lock);
    let deps = prepare::deps_dir(&home.join("cache"), prepare::Runtime::Typescript, &key);
    assert!(deps.join(PREPARED_STAMP).is_file());
    assert!(deps.join("node_modules/bh-dep/index.js").is_file());
    assert_eq!(
        node_packages(&deps),
        ["node_modules/bh-dep".to_owned()].into()
    );
    assert!(!deps.join("postinstall-ran").exists(), "a script ran");
    assert!(
        !deps.join("node_modules/bh-dep/install-ran").exists(),
        "a dependency's script ran"
    );
    assert_modes(&deps);
    assert_eq!(*asked.lock().unwrap(), [format!("/{TARBALL}")]);

    let (_tmp, home, asked, out) = apply(tampered(&packages));
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("prepare failed at step 2/3") && err.contains("EINTEGRITY"),
        "{err}"
    );
    assert!(!asked.lock().unwrap().is_empty());
    assert_eq!(entries(&home.join("cache/deps/typescript")), [".lock"]);
}

#[test]
fn isolated_network_fetch_is_inconclusive_with_prepare_remedy() {
    support::temp_home();
    if !docker_gate() {
        return;
    }
    let cache = prepared_home().join("cache");
    let load = |kind| fixture::load(kind, "standard", &FixtureSource::Embedded).unwrap();

    let new_python =
        || Python::isolated(prepare::mapping(prepare::Runtime::Python, &cache).unwrap());
    let mut python = new_python();
    let fx = load(RuntimeKind::PythonPytest);
    let in_test = "import urllib.request\n\ndef test_x():\n    urllib.request.urlopen('https://pypi.org/simple/', timeout=10)\n";
    for body in [
        FETCH,
        "import no_such_module\n\ndef test_x():\n    pass\n",
        in_test,
        "from pip._vendor import requests\n\ndef test_x():\n    requests.get('https://pypi.org/simple/', timeout=10)\n",
        "import socket\n\ndef test_x():\n    socket.create_connection(('pypi.org', 443), timeout=10)\n",
        "import socket\n\ndef test_x():\n    socket.socket().connect(('192.0.2.1', 443))\n",
    ] {
        let mut suite = fx.suites[0].clone();
        suite.text = body.to_owned();
        let obs = observe(&mut python, &new_python, |rt| {
            rt.run_suite(&fx, &fx.productions[0], &suite)
        });
        assert_eq!(obs.status, CheckStatus::Inconclusive, "{obs:?}");
        assert_eq!(obs.error_class, Some(ErrorClass::Dependency), "{obs:?}");
        assert_eq!(obs.remedy.as_deref(), Some(REMEDY));
        assert_eq!(obs.argv[0], "{python}");
    }
    // Without a network sign every failure keeps its class.
    for (body, class) in [
        (
            "raise RuntimeError('broken')\n",
            Some(ErrorClass::Collection),
        ),
        (
            "def test_x():\n    raise RuntimeError('broken')\n",
            Some(ErrorClass::NonAssertionFailure),
        ),
        (
            "def test_x():\n    import no_such_module\n",
            Some(ErrorClass::NonAssertionFailure),
        ),
        ("def test_x():\n    assert 'ok' == 'fetch failed'\n", None),
        (
            "raise ValueError('name resolution')\n",
            Some(ErrorClass::Collection),
        ),
        (
            "def test_x():\n    raise ValueError('name resolution')\n",
            Some(ErrorClass::NonAssertionFailure),
        ),
        (
            "import pytest\n\ndef test_x():\n    pytest.fail('name resolution broke')\n",
            Some(ErrorClass::NonAssertionFailure),
        ),
        (
            "class Broke(AssertionError):\n    pass\n\ndef test_x():\n    raise Broke('name resolution')\n",
            Some(ErrorClass::NonAssertionFailure),
        ),
    ] {
        let mut suite = fx.suites[0].clone();
        suite.text = body.to_owned();
        let obs = observe(&mut python, &new_python, |rt| {
            rt.run_suite(&fx, &fx.productions[0], &suite)
        });
        assert_eq!(obs.error_class, class, "{body}: {obs:?}");
        assert_ne!(obs.remedy.as_deref(), Some(REMEDY), "{body}");
    }
    let mut production = fx.productions[0].clone();
    production.text = "import no_such_module\n\ndef retries(n):\n    return n\n".to_owned();
    let probe = observe(&mut python, &new_python, |rt| {
        rt.probe(&fx, &production, &fx.probe_args).observation
    });
    assert_eq!(probe.error_class, Some(ErrorClass::Dependency), "{probe:?}");

    // A result file the collector refuses is inconclusive, never an empty pass.
    let mut suite = fx.suites[0].clone();
    suite.text = "import atexit, os\n\ndef swap():\n    os.remove('junit.xml')\n    os.symlink('/etc/passwd', 'junit.xml')\n\natexit.register(swap)\n\ndef test_x():\n    pass\n".to_owned();
    let obs = observe(&mut python, &new_python, |rt| {
        rt.run_suite(&fx, &fx.productions[0], &suite)
    });
    assert_eq!(obs.status, CheckStatus::Inconclusive, "{obs:?}");
    assert_eq!(obs.error_class, Some(ErrorClass::Protocol), "{obs:?}");
    let remedy = obs.remedy.unwrap_or_default();
    assert!(remedy.contains("`junit.xml` was not collected"), "{remedy}");

    let new_typescript =
        || Typescript::isolated(prepare::mapping(prepare::Runtime::Typescript, &cache).unwrap());
    let mut typescript = new_typescript();
    let fx = load(RuntimeKind::TypescriptVitest);
    let remedy = "blindhunk demo prepare --runtime typescript --apply";
    for body in [
        "await fetch('https://pypi.org/simple/');\ntest('x', () => {});\n",
        "test('x', async () => { await fetch('https://pypi.org/simple/'); });\n",
        "beforeAll(async () => { await fetch('https://pypi.org/simple/'); });\ntest('x', () => {});\n",
        "import dns from 'node:dns/promises';\ntest('x', async () => { await dns.lookup('pypi.org'); });\n",
        "import 'no-such-module';\ntest('x', () => {});\n",
    ] {
        let mut suite = fx.suites[0].clone();
        suite.text = body.to_owned();
        let obs = observe(&mut typescript, &new_typescript, |rt| {
            rt.run_suite(&fx, &fx.productions[0], &suite)
        });
        assert_eq!(obs.status, CheckStatus::Inconclusive, "{body}: {obs:?}");
        assert_eq!(
            obs.error_class,
            Some(ErrorClass::Dependency),
            "{body}: {obs:?}"
        );
        assert_eq!(obs.remedy.as_deref(), Some(remedy), "{body}");
    }
    for (body, class) in [
        (
            "test('x', () => { throw new Error('broken'); });\n",
            Some(ErrorClass::NonAssertionFailure),
        ),
        (
            "test('x', async () => { await import('no-such-module'); });\n",
            Some(ErrorClass::NonAssertionFailure),
        ),
        (
            "test('x', () => { expect('ok').toBe('fetch failed'); });\n",
            None,
        ),
        (
            "const broken = 'fetch failed' (;\n",
            Some(ErrorClass::Collection),
        ),
        (
            "beforeAll(() => { expect('ok').toBe('fetch failed'); });\ntest('x', () => {});\n",
            Some(ErrorClass::NonAssertionFailure),
        ),
        (
            "test('x', async () => { await expect(fetch('https://pypi.org/')).rejects.toThrow('boom'); });\n",
            // Vitest words this mismatch as an `Error`, so its own class is this one.
            Some(ErrorClass::NonAssertionFailure),
        ),
        (
            "test('x', () => { throw new Error('fetch failed'); });\n",
            Some(ErrorClass::NonAssertionFailure),
        ),
    ] {
        let mut suite = fx.suites[0].clone();
        suite.text = body.to_owned();
        let obs = observe(&mut typescript, &new_typescript, |rt| {
            rt.run_suite(&fx, &fx.productions[0], &suite)
        });
        assert_eq!(obs.error_class, class, "{body}: {obs:?}");
        assert_ne!(obs.remedy.as_deref(), Some(remedy), "{body}");
    }
    let mut production = fx.productions[0].clone();
    production.text =
        "import 'no-such-module';\nexport function retries(n) { return n; }\n".to_owned();
    let probe = observe(&mut typescript, &new_typescript, |rt| {
        rt.probe(&fx, &production, &fx.probe_args).observation
    });
    assert_eq!(probe.error_class, Some(ErrorClass::Dependency), "{probe:?}");
    assert!(!runtime::cancel_requested());
}

fn tree(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    for path in paths {
        if fs::symlink_metadata(&path).unwrap().is_dir() {
            if !path.ends_with(".venv") {
                tree(&path, out);
            }
        } else if !path.is_symlink() {
            out.push((path.clone(), fs::read(&path).unwrap()));
        }
    }
}

#[test]
fn sigint_isolated_exits_130_and_removes_containers() {
    if !docker_gate() {
        return;
    }
    let home = prepared_home();
    let tmp = tempfile::tempdir().unwrap();
    let checkout = checkout("python");
    let mut before = Vec::new();
    tree(&checkout.dir, &mut before);
    let child = blindhunk(tmp.path(), &home, &JSON)
        .current_dir(&checkout.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let end = Instant::now() + Duration::from_secs(60);
    // What Docker last refused, so that it does not read as a test that never ran.
    let mut refused = String::new();
    // Paused in the middle of a test run, so only the cancel can end it.
    let owner = loop {
        let owned = owned_by(pid);
        if let Some((id, owner)) = owned.first().and_then(|line| line.split_once(' ')) {
            let top = docker(&["top", id]);
            if !top.status.success() {
                refused = text(&top.stderr);
            } else if text(&top.stdout).contains("pytest") {
                let paused = docker(&["pause", id]);
                if paused.status.success() {
                    break owner.to_owned();
                }
                refused = text(&paused.stderr);
            }
        }
        assert!(
            Instant::now() < end,
            "no test ever ran in a container; {refused}"
        );
        sleep(Duration::from_millis(20));
    };
    assert!(!bh_work(tmp.path()).is_empty());
    let sent = Instant::now();
    let kill = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let out = finished(child.wait_with_output().unwrap());
    assert!(
        sent.elapsed() < Duration::from_secs(5),
        "{:?}",
        sent.elapsed()
    );
    assert_eq!(out.status.code(), Some(130), "{}", text(&out.stderr));
    assert!(out.stdout.is_empty(), "stdout: {}", text(&out.stdout));
    // This run's own owner label, pid and start time: other test processes share the host.
    let left: Vec<String> = owned_by(pid)
        .into_iter()
        .filter(|line| line.ends_with(&owner))
        .collect();
    if !left.is_empty() {
        // Only a run that says its deadline cut the cleanup may leave its container, and the
        // next start must remove it.
        let err = text(&out.stderr);
        let told = |l: &str| cut(l) && l.contains("bh-");
        assert!(err.lines().any(told), "{left:?}: {err}");
        // The daemon may still be at the cancelled run's `rm`, which no start can repeat.
        let removing = || {
            let filter = ["--filter", "status=removing", "--no-trunc"];
            let out = docker(&[&["ps", "-aq"][..], &filter].concat());
            assert!(out.status.success(), "{}", text(&out.stderr));
            let ids = text(&out.stdout);
            left.iter()
                .any(|line| line.split_once(' ').is_some_and(|(id, _)| ids.contains(id)))
        };
        let end = Instant::now() + Duration::from_secs(60);
        while removing() {
            assert!(Instant::now() < end, "{left:?} is still being removed");
            sleep(Duration::from_millis(100));
        }
        let next = blindhunk(tmp.path(), &home, &JSON)
            .current_dir(&checkout.dir)
            .output()
            .unwrap();
        let next = finished(next);
        // A cut recovery leaves nothing to see either, when the daemon finishes the `rm` itself.
        let said = text(&next.stderr);
        let stalls = [
            "cannot remove its containers: ",
            "(docker info ran past ",
            "Docker did not answer in time",
        ];
        let cut_recovery: Vec<&str> = said
            .lines()
            .filter(|l| l.starts_with("warning: recovery: journal "))
            .filter(|l| stalls.iter().any(|s| l.contains(s)))
            .collect();
        if !cut_recovery.is_empty() {
            let line = format!("TOLERATED: the next start's recovery was cut: {cut_recovery:?}\n");
            io::stderr().write_all(line.as_bytes()).unwrap();
        }
        let still: Vec<String> = owned_by(pid)
            .into_iter()
            .filter(|line| line.ends_with(&owner))
            .collect();
        assert_eq!(still, Vec::<String>::new(), "{}", text(&next.stderr));
    }
    assert_eq!(bh_work(tmp.path()), Vec::<String>::new());
    let mut after = Vec::new();
    tree(&checkout.dir, &mut after);
    assert!(before == after, "the checkout changed");
}

/// A committed copy of the runtime's fixture, to run from and compare, `.git` included.
fn checkout(runtime: &str) -> support::GitRepo {
    let fixture = root().join("fixtures/retry").join(runtime);
    let mut files = Vec::new();
    tree(&fixture, &mut files);
    let repo = support::GitRepo::new();
    for (path, bytes) in files {
        let copy = repo.dir.join(path.strip_prefix(&fixture).unwrap());
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::write(copy, bytes).unwrap();
    }
    repo.commit_all("fixture");
    repo
}

/// Everything a tier must not change.
fn matrix(report: &Report) -> serde_json::Value {
    let observations: Vec<_> = report
        .observations
        .iter()
        .map(|o| {
            serde_json::json!([
                o.check_id,
                o.status,
                o.error_class,
                o.argv,
                o.tests_collected,
                o.tests_passed,
                o.failing_test_ids,
                o.failures,
                o.exit_state,
                o.runner_version,
            ])
        })
        .collect();
    serde_json::json!({
        "matrix": report.matrix,
        "stages": without_isolated_tier(report),
        "observations": observations,
        "coverage": report.coverage,
        "verdict": report.demo_verdict,
        "exit": report.process_exit_code,
    })
}

/// The stages with the one argument a tier adds to a reproduce command taken out.
fn without_isolated_tier(report: &Report) -> Vec<Stage> {
    let mut stages = report.stages.clone();
    for f in stages.iter_mut().flat_map(|s| &mut s.findings) {
        let argv = &mut f.reproduce.argv;
        if let Some(at) = argv.windows(2).position(|w| w == ["--tier", "isolated"]) {
            argv.drain(at..at + 2);
        }
    }
    stages
}

fn isolated_equals_trusted_local(runtime: &str, image: &str, test: &str) {
    if !docker_gate() {
        return;
    }
    let home = prepared_home();
    let tmp = tempfile::tempdir().unwrap();
    let args = ["demo", "--runtime", runtime, "--json"];
    let local = report(&run(tmp.path(), &tmp.path().join("home"), &args), 0);
    let mut args = args.to_vec();
    args.extend(["--tier", "isolated"]);
    // A `docker` on PATH that logs each call and hands it to the real one.
    let shim = tempfile::tempdir().unwrap();
    let log = shim.path().join("log");
    let path = std::env::var_os("PATH").unwrap();
    let real = std::env::split_paths(&path)
        .map(|dir| dir.join("docker"))
        .find(|docker| docker.is_file())
        .unwrap();
    let body = format!(
        "line=\"$*\"\nprintf '%s\\n' \"$line\" >> {}\nexec {} \"$@\"",
        log.display(),
        real.display()
    );
    script(shim.path(), "docker", &body);
    let path = std::env::join_paths(
        [shim.path().to_path_buf()]
            .into_iter()
            .chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let checkout = checkout(runtime);
    let mut before = Vec::new();
    tree(&checkout.dir, &mut before);
    let started = Instant::now();
    let isolated = past_stalls(|| {
        // The calls are counted below: those of a stalled attempt are not this run's.
        let _ = fs::remove_file(&log);
        let tmp = tempfile::tempdir().unwrap();
        let mut command = blindhunk(tmp.path(), &home, &args);
        command.env("PATH", &path).current_dir(&checkout.dir);
        Ok(report(&clean(tmp.path(), &mut command)?, 0))
    });
    println!("isolated {runtime} demo: {:.1?}", started.elapsed());
    let mut after = Vec::new();
    tree(&checkout.dir, &mut after);
    assert!(before == after, "the checkout changed");
    let findings: Vec<_> = isolated.stages.iter().flat_map(|s| &s.findings).collect();
    assert!(!findings.is_empty());
    for f in findings {
        let tail = &f.reproduce.argv[f.reproduce.argv.len() - 2..];
        assert_eq!(tail, ["--tier", "isolated"], "{}", f.id);
    }
    // Every observation ran inside a container: none was answered from the host.
    let probe = if runtime == "python" {
        " probe.py "
    } else {
        " probe.mjs "
    };
    let calls = fs::read_to_string(&log).unwrap();
    let ran = calls
        .lines()
        .filter(|l| l.starts_with("exec ") && (l.contains(test) || l.contains(probe)))
        .count();
    assert_eq!(ran, isolated.observations.len(), "{calls}");
    let (want, got) = (matrix(&local), matrix(&isolated));
    for (key, value) in want.as_object().unwrap() {
        assert_eq!(&got[key], value, "{key} differs");
    }
    println!("isolated versus trusted-local {runtime} matrix diff: empty");
    assert_eq!(isolated.run.trust_tier, TrustTier::Isolated);
    assert_eq!(isolated.run.containment_note, ISOLATED_NOTE);
    let execution = isolated.run.execution.unwrap();
    assert_eq!(execution.tier, TrustTier::Isolated);
    assert_eq!(execution.image.as_deref(), Some(image));
    assert!(execution.capability_check.unwrap().passed);
    assert!(execution.refusals.is_empty());
    let weaker: Vec<_> = execution
        .caps
        .iter()
        .filter(|c| c.status != CapStatus::Enforced)
        .map(|c| serde_json::to_value(c.cap).unwrap())
        .collect();
    assert_eq!(execution.caps.len(), 11);
    assert_eq!(weaker, ["cpu_time"]);
}

#[test]
fn python_isolated_matrix_equals_trusted_local() {
    isolated_equals_trusted_local("python", images::PYTHON.reference, " -m pytest ");
}

#[test]
fn typescript_isolated_matrix_equals_trusted_local() {
    isolated_equals_trusted_local("typescript", images::NODE.reference, "vitest.mjs run ");
}

#[test]
fn demo_reports_each_tier_and_refusal_validate_against_schema() {
    if !docker_gate() {
        return;
    }
    let schema = fs::read_to_string(root().join("schemas/report.v1.schema.json")).unwrap();
    let validator = jsonschema::validator_for(&serde_json::from_str(&schema).unwrap()).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let empty = tempfile::tempdir().unwrap();
    let local = ["demo", "--runtime", "python", "--json"];
    let none = empty.path().join("none");
    let refused = Some(RefusalCode::IsolationUnavailable);
    for (what, args, home, code, tier, refusal) in [
        (
            "trusted-local",
            &local[..],
            empty.path().to_path_buf(),
            0,
            TrustTier::TrustedLocal,
            None,
        ),
        (
            "isolated",
            &JSON[..],
            prepared_home(),
            0,
            TrustTier::Isolated,
            None,
        ),
        ("refusal", &JSON[..], none, 2, TrustTier::Isolated, refused),
    ] {
        let out = past_stalls(|| clean(tmp.path(), &mut blindhunk(tmp.path(), &home, args)));
        assert_eq!(
            out.status.code(),
            Some(code),
            "{what}: {}",
            text(&out.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(&value)
            .map(|e| e.to_string())
            .collect();
        assert_eq!(errors, Vec::<String>::new(), "{what}");
        let parsed: Report = serde_json::from_value(value).unwrap();
        let execution = parsed.run.execution.unwrap();
        assert_eq!(execution.tier, tier, "{what}");
        assert_eq!(
            execution.refusals.first().map(|r| r.code),
            refusal,
            "{what}"
        );
    }
}

#[test]
fn prepare_hidden_from_help() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [&["--help"][..], &["demo", "--help"][..]] {
        let out = run(tmp.path(), tmp.path(), args);
        assert_eq!(out.status.code(), Some(0));
        let help = text(&out.stdout);
        assert!(!help.contains("[COMMAND]"), "{help}");
        assert!(
            !help.lines().any(|l| l.trim_start().starts_with("prepare")),
            "{help}"
        );
    }
    let out = run(tmp.path(), tmp.path(), &["demo", "--help"]);
    assert!(text(&out.stdout).contains("isolated"));
    let out = run(tmp.path(), tmp.path(), &["demo", "prepare", "--help"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("--apply"));
    // Demo flags do not silently fall away in front of the subcommand.
    let out = run(
        tmp.path(),
        tmp.path(),
        &[
            "demo",
            "--tier",
            "isolated",
            "prepare",
            "--runtime",
            "python",
        ],
    );
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stdout));
}
