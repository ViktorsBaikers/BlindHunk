#![cfg(target_os = "linux")]

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

mod support;

use blindhunk_cli::cli::{Cli, CliError, ErrorCode};
use blindhunk_cli::fixture::{self, FixtureSource};
use blindhunk_cli::prepare;
use blindhunk_cli::runtime::{self, Runtime, python::Python, typescript::Typescript};
use blindhunk_core::report::{
    CapStatus, CheckStatus, ErrorClass, RefusalCode, Report, RuntimeKind, Stage, TrustTier,
};
use blindhunk_repo::store::Location;
use blindhunk_runner::oci::{PREPARED_STAMP, images};
use blindhunk_runner::outcome::ISOLATED_NOTE;
use clap::Parser;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const REMEDY: &str = "blindhunk demo prepare --runtime python --apply";
const DOCKER_STEP: &str = "install or start Docker so that docker version succeeds, then run ";
const FETCH: &str = include_str!("fixtures/python/fetch/test_fetch.py");

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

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
        println!("NOT-RUN: docker unavailable: `docker version` failed");
    }
    up
}

fn blindhunk(tmp: &Path, home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .env("TMPDIR", tmp)
        .env("BLINDHUNK_HOME", home);
    cmd
}

fn run(tmp: &Path, home: &Path, args: &[&str]) -> Output {
    blindhunk(tmp, home, args)
        .output()
        .expect("spawn blindhunk")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn report(out: &Output, code: i32) -> Report {
    assert_eq!(out.status.code(), Some(code), "{}", text(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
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

/// Runs to the end and asserts that nothing of the run is left.
fn run_clean(tmp: &Path, home: &Path, args: &[&str]) -> Output {
    clean(tmp, &mut blindhunk(tmp, home, args))
}

fn clean(tmp: &Path, command: &mut Command) -> Output {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let out = child.wait_with_output().unwrap();
    assert_eq!(owned_by(pid), Vec::<String>::new(), "{}", text(&out.stderr));
    assert_eq!(bh_work(tmp), Vec::<String>::new());
    out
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

    // The real lockfile, over a crashed prepare's leftovers and a wrong stamp, twice at once.
    let home = tmp.path().join("home");
    let cache = home.join("cache");
    let deps = deps_of(&cache, "python");
    let stale = deps.parent().unwrap().join(".tmp-crashed");
    fs::create_dir_all(stale.join("venv")).unwrap();
    fs::create_dir_all(&deps).unwrap();
    fs::write(deps.join(PREPARED_STAMP), "another image\n0000\n").unwrap();
    let args = ["demo", "prepare", "--runtime", "python", "--apply"];
    let both: Vec<Output> = [(), ()]
        .map(|()| {
            blindhunk(tmp.path(), &home, &args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .into_iter()
        .map(|child| child.wait_with_output().unwrap())
        .collect();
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
    let key = deps.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(entries(deps.parent().unwrap()), [".lock".to_owned(), key]);
    let lock = fs::read(lockfile("python")).unwrap();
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
    let installed: BTreeSet<String> = text(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once("=="))
        .map(|(name, _)| name.to_ascii_lowercase())
        .filter(|name| name != "pip")
        .collect();
    let want = ["iniconfig", "packaging", "pluggy", "pygments", "pytest"];
    assert_eq!(installed, want.map(String::from).into());
}

#[test]
fn prepare_typescript_apply_ignores_scripts() {
    if !docker_gate() {
        return;
    }
    support::temp_home();
    let source = tempfile::tempdir().unwrap();
    let real = root().join("fixtures/retry/typescript");
    fs::copy(
        real.join("package-lock.json"),
        source.path().join("package-lock.json"),
    )
    .unwrap();
    let mut package: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(real.join("package.json")).unwrap()).unwrap();
    package["scripts"] = serde_json::json!({"postinstall": "touch postinstall-ran"});
    fs::write(source.path().join("package.json"), package.to_string()).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let location = Location {
        data: tmp.path().join("data"),
        cache: tmp.path().join("cache"),
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let runtime = prepare::Runtime::Typescript;
    let code = prepare::apply(runtime, source.path(), &location, &mut out, &mut err);
    assert_eq!(code, 0, "{}", text(&err));
    assert!(
        text(&err).contains("prepare: step 2/3: npm ci"),
        "{}",
        text(&err)
    );
    let deps = deps_of(&location.cache, "typescript");
    assert!(deps.join(PREPARED_STAMP).is_file());
    assert!(deps.join("node_modules/vitest/vitest.mjs").is_file());
    assert!(!deps.join("postinstall-ran").exists(), "a script ran");
    assert_modes(&deps);
}

#[test]
fn isolated_network_fetch_is_inconclusive_with_prepare_remedy() {
    support::temp_home();
    if !docker_gate() {
        return;
    }
    let cache = prepared_home().join("cache");
    let load = |kind| fixture::load(kind, "standard", &FixtureSource::Embedded).unwrap();

    let python = Python::isolated(prepare::mapping(prepare::Runtime::Python, &cache).unwrap());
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
        let obs = python.run_suite(&fx, &fx.productions[0], &suite);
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
        let obs = python.run_suite(&fx, &fx.productions[0], &suite);
        assert_eq!(obs.error_class, class, "{body}: {obs:?}");
        assert_ne!(obs.remedy.as_deref(), Some(REMEDY), "{body}");
    }
    let mut production = fx.productions[0].clone();
    production.text = "import no_such_module\n\ndef retries(n):\n    return n\n".to_owned();
    let probe = python.probe(&fx, &production, &fx.probe_args).observation;
    assert_eq!(probe.error_class, Some(ErrorClass::Dependency), "{probe:?}");

    // A result file the collector refuses is inconclusive, never an empty pass.
    let mut suite = fx.suites[0].clone();
    suite.text = "import atexit, os\n\ndef swap():\n    os.remove('junit.xml')\n    os.symlink('/etc/passwd', 'junit.xml')\n\natexit.register(swap)\n\ndef test_x():\n    pass\n".to_owned();
    let obs = python.run_suite(&fx, &fx.productions[0], &suite);
    assert_eq!(obs.status, CheckStatus::Inconclusive, "{obs:?}");
    assert_eq!(obs.error_class, Some(ErrorClass::Protocol), "{obs:?}");
    let remedy = obs.remedy.unwrap_or_default();
    assert!(remedy.contains("`junit.xml` was not collected"), "{remedy}");

    let typescript =
        Typescript::isolated(prepare::mapping(prepare::Runtime::Typescript, &cache).unwrap());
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
        let obs = typescript.run_suite(&fx, &fx.productions[0], &suite);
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
        let obs = typescript.run_suite(&fx, &fx.productions[0], &suite);
        assert_eq!(obs.error_class, class, "{body}: {obs:?}");
        assert_ne!(obs.remedy.as_deref(), Some(remedy), "{body}");
    }
    let mut production = fx.productions[0].clone();
    production.text =
        "import 'no-such-module';\nexport function retries(n) { return n; }\n".to_owned();
    let probe = typescript
        .probe(&fx, &production, &fx.probe_args)
        .observation;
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
    let end = Instant::now() + Duration::from_secs(30);
    let docker = |args: &[&str]| Command::new("docker").args(args).output().unwrap();
    // Paused in the middle of a test run, so only the cancel can end it.
    let owner = loop {
        let owned = owned_by(pid);
        if let Some((id, owner)) = owned.first().and_then(|line| line.split_once(' '))
            && text(&docker(&["top", id]).stdout).contains("pytest")
            && docker(&["pause", id]).status.success()
        {
            break owner.to_owned();
        }
        assert!(Instant::now() < end, "no test ever ran in a container");
        sleep(Duration::from_millis(20));
    };
    assert!(!bh_work(tmp.path()).is_empty());
    let sent = Instant::now();
    let kill = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let out = child.wait_with_output().unwrap();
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
        let late = [
            "the cleanup deadline after a cancel or a timeout passed",
            "the output of docker ps was not read to its end in time",
        ];
        let err = text(&out.stderr);
        let told = |l: &str| {
            l.starts_with("warning: left behind: ") && late.iter().any(|why| l.contains(why))
        };
        assert!(err.lines().any(told), "{left:?}: {err}");
        let next = blindhunk(tmp.path(), &home, &JSON)
            .current_dir(&checkout.dir)
            .output()
            .unwrap();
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
    let mut command = blindhunk(tmp.path(), &home, &args);
    command.env("PATH", path).current_dir(&checkout.dir);
    let isolated = report(&clean(tmp.path(), &mut command), 0);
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
        let out = run(tmp.path(), &home, args);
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
