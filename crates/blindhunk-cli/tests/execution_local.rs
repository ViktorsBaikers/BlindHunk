#![cfg(target_os = "linux")]

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use blindhunk_core::report::{Backend, Cap, CapStatus, ErrorClass, Report, State, TrustTier};
use blindhunk_runner::outcome::{TRUSTED_LOCAL_NOTE, TRUSTED_LOCAL_RISKS};

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const REMEDY: &str =
    "add `--runtime python` or `--runtime typescript`, or drop `--tier` to run the native demo";

const MATRIX: [(&str, u32, u32, &[&str]); 9] = [
    ("old@base", 6, 6, &[]),
    ("old@candidate", 5, 6, &["test_zero"]),
    ("old@corrected", 6, 6, &[]),
    ("candidate@base", 6, 7, &["test_nine"]),
    ("candidate@candidate", 7, 7, &[]),
    ("candidate@corrected", 7, 7, &[]),
    ("restored@base", 6, 7, &["test_nine"]),
    ("restored@candidate", 6, 7, &["test_zero"]),
    ("restored@corrected", 7, 7, &[]),
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn blindhunk(tmp: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .env("TMPDIR", tmp)
        .env("BLINDHUNK_HOME", tmp.join("home"));
    cmd
}

fn run(tmp: &Path, args: &[&str]) -> Output {
    blindhunk(tmp, args).output().expect("spawn blindhunk")
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The line `path` holds once a child has written it.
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

fn signal(name: &str, pid: &str) -> bool {
    let kill = Command::new("kill").args([name, pid]).status().unwrap();
    kill.success()
}

fn bh_work(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("bh-work-"))
        .collect()
}

fn matrix_unchanged_with_execution(runtime: &str, provisioned: &str) {
    let marker = root().join("fixtures/retry").join(provisioned);
    assert!(marker.is_file(), "{} is not provisioned", marker.display());
    let tmp = tempfile::tempdir().unwrap();
    for tier in [&[][..], &["--tier", "trusted-local"][..]] {
        let mut args = vec!["demo", "--runtime", runtime, "--json"];
        args.extend_from_slice(tier);
        let out = run(tmp.path(), &args);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Report = serde_json::from_slice(&out.stdout).unwrap();
        let observed: Vec<_> = report
            .matrix
            .cells
            .iter()
            .map(|c| {
                let failing: Vec<_> = c.failing_test_ids.iter().map(String::as_str).collect();
                (c.cell_id.as_str(), c.passed, c.total, failing)
            })
            .collect();
        let expected: Vec<_> = MATRIX
            .iter()
            .map(|(i, p, t, f)| (*i, *p, *t, f.to_vec()))
            .collect();
        assert_eq!(observed, expected);
        let states: Vec<State> = report.stages.iter().map(|s| s.verdict.state).collect();
        assert_eq!(states, [State::Fail, State::Fail, State::Pass]);
        assert_eq!(report.run.trust_tier, TrustTier::TrustedLocal);
        assert_eq!(report.run.containment_note, TRUSTED_LOCAL_NOTE);
        let execution = report.run.execution.expect("run.execution");
        assert_eq!(execution.tier, TrustTier::TrustedLocal);
        assert_eq!(execution.backend, Backend::Local);
        assert_eq!((execution.image, execution.capability_check), (None, None));
        assert_eq!(execution.containment_note, TRUSTED_LOCAL_NOTE);
        assert!(execution.refusals.is_empty());
        assert_eq!(execution.residual_risks, TRUSTED_LOCAL_RISKS);
        assert_eq!(execution.recovered_runs, 0);
        let caps: Vec<_> = execution
            .caps
            .iter()
            .map(|c| (c.cap, c.limit, c.status))
            .collect();
        use CapStatus::{Detected, Enforced, NotEnforced};
        assert_eq!(
            caps,
            [
                (Cap::WallTime, 60_000, Enforced),
                (Cap::Stdout, 1 << 20, Enforced),
                (Cap::Stderr, 1 << 20, Enforced),
                (Cap::ScratchBytes, 256 << 20, Detected),
                (Cap::ScratchFiles, 10_000, Detected),
                (Cap::FileSize, 256 << 20, Enforced),
                (Cap::Memory, 2 << 30, Detected),
                (Cap::Processes, 256, Detected),
                (Cap::CpuTime, 60_000, Enforced),
                (Cap::CpuRate, 2, NotEnforced),
                (Cap::ArtifactCount, 64, Enforced),
                (Cap::ArtifactBytes, 256 << 20, Enforced),
            ]
        );
        assert!(bh_work(tmp.path()).is_empty());
    }
}

#[test]
fn python_trusted_local_matrix_unchanged_with_execution() {
    matrix_unchanged_with_execution("python", "python/.venv/bin/python");
}

#[test]
fn typescript_trusted_local_matrix_unchanged_with_execution() {
    matrix_unchanged_with_execution("typescript", "typescript/node_modules/vitest/vitest.mjs");
}

/// Every fixture file (the provisioned environment aside) with its bytes.
fn tree(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
    let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        if e.file_name() == ".venv" {
            continue;
        }
        if e.path().is_dir() {
            tree(&e.path(), out);
        } else {
            out.push((e.path(), fs::read(e.path()).unwrap()));
        }
    }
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

#[test]
fn sigint_trusted_local_exits_130_and_cleans_up() {
    let python = root().join("fixtures/retry/python/.venv/bin/python");
    assert!(python.is_file(), "pytest is not provisioned");
    // `--fixture-dir` is native-only, so the checkout the run could touch is the directory it is
    // started from: a committed copy of the fixture, `.git` included in the comparison.
    let checkout = support::GitRepo::new();
    let mut source = Vec::new();
    let fixture = root().join("fixtures/retry/python");
    tree(&fixture, &mut source);
    for (path, bytes) in &source {
        let copy = checkout.dir.join(path.strip_prefix(&fixture).unwrap());
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::write(copy, bytes).unwrap();
    }
    checkout.commit_all("fixture");
    let mut before = Vec::new();
    tree(&checkout.dir, &mut before);
    assert!(before.len() > source.len());
    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let pidfile = scratch.path().join("pids");
    // The real interpreter, holding each pytest cell open with a child so the signal lands mid-run.
    let wrapper = scratch.path().join("python");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = pytest ] && {{ sleep 60 &\necho \"$$ $!\" > {}\nwait\n}}; done\nexec {} \"$@\"\n",
            pidfile.display(),
            python.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let child = blindhunk(tmp.path(), &["demo", "--runtime", "python", "--json"])
        .env("BLINDHUNK_PYTHON", &wrapper)
        .current_dir(&checkout.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    sleep(Duration::from_secs(1));
    let end = Instant::now() + Duration::from_secs(60);
    let pids = loop {
        match fs::read_to_string(&pidfile) {
            Ok(text) if text.ends_with('\n') => break text,
            _ => assert!(Instant::now() < end, "no cell ever started"),
        }
        sleep(Duration::from_millis(20));
    };
    assert!(!bh_work(tmp.path()).is_empty());
    let sent = Instant::now();
    let kill = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let out = child.wait_with_output().unwrap();
    assert!(
        sent.elapsed() < Duration::from_secs(5),
        "{:?}",
        sent.elapsed()
    );
    assert_eq!(out.status.code(), Some(130));
    assert!(out.stdout.is_empty(), "stdout: {:?}", out.stdout);
    for pid in pids.split_whitespace() {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let state = stat.rsplit(')').next().unwrap_or_default().trim_start();
        assert!(
            state.is_empty() || state.starts_with('Z'),
            "{pid} survives: {stat}"
        );
    }
    assert_eq!(survivors(tmp.path()), Vec::<String>::new());
    assert_eq!(bh_work(tmp.path()), Vec::<String>::new());
    let mut after = Vec::new();
    tree(&checkout.dir, &mut after);
    assert!(before == after, "the checkout changed");
    let mut real = Vec::new();
    tree(&fixture, &mut real);
    assert!(source == real, "the fixture changed");
}

#[test]
fn native_rejects_tier_with_exit_three() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [
        &[
            "demo",
            "--runtime",
            "native",
            "--tier",
            "trusted-local",
            "--json",
        ][..],
        &["demo", "--tier", "trusted-local", "--json"][..],
    ] {
        let out = run(tmp.path(), args);
        assert_eq!(out.status.code(), Some(3), "{args:?}");
        assert!(out.stdout.is_empty());
        let body: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(body["error"]["code"], "tier_not_applicable");
        assert_eq!(body["error"]["remedy"], REMEDY);
    }
    let out = run(tmp.path(), &["demo", "--tier", "trusted-local"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains(REMEDY));
    let out = run(
        tmp.path(),
        &[
            "demo",
            "--tier",
            "trusted-local",
            "--replay",
            "x.json",
            "--json",
        ],
    );
    assert_eq!(out.status.code(), Some(3));
    let body: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(body["error"]["code"], "conflicting_arguments");
    let readme = fs::read_to_string(root().join("README.md")).unwrap();
    assert!(readme.contains(REMEDY) && readme.contains("refusals[]"));
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn cli_has_no_direct_spawn() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&src, &mut files);
    assert!(!files.is_empty());
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        // Unit-test modules close each file; everything before them ships.
        let (shipped, tests) = text.split_once("mod tests {").unwrap_or((&text, ""));
        if !tests.is_empty() {
            let indent = &shipped[shipped.rfind('\n').map_or(0, |i| i + 1)..];
            let close = format!("\n{indent}}}\n");
            let (_, rest) = tests.split_once(&close).expect("the test module closes");
            assert!(
                rest.lines().all(|l| matches!(l.trim(), "" | "}")),
                "{}: code follows the test module",
                file.display()
            );
        }
        for (number, line) in shipped.lines().enumerate() {
            for needle in [
                "Command::new",
                "process::Command",
                "process::{",
                ".spawn()",
                "syscall(",
                "kill_process",
                "process_group",
                "kill(",
                "killpg",
                "signal(",
                "sigaction",
                "kill_group",
            ] {
                assert!(
                    line.trim_start().starts_with("//") || !line.contains(needle),
                    "{}:{}: {line}",
                    file.display(),
                    number + 1
                );
            }
        }
    }
    assert!(!src.join("runtime/cancel.rs").exists());
}

#[test]
fn sigterm_ends_snapshot_by_the_signal() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let marker = bin.path().join("held");
    // A `git` that never answers in time, so the signal lands mid-run.
    let body = format!("echo $$ > {}\nexec /bin/sleep 120", marker.display());
    script(bin.path(), "git", &body);
    let mut child = blindhunk(tmp.path(), &["snapshot"])
        .env("PATH", bin.path())
        .current_dir(checkout.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let held = wait_for(&marker);
    assert!(signal("-TERM", &child.id().to_string()));
    let status = child.wait().unwrap();
    signal("-KILL", held.trim());
    assert_eq!(status.signal(), Some(15), "{status:?}");
}

#[test]
fn scratch_paths_never_reach_the_report() {
    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    // The run's `HOME` and `TMPDIR` go to stderr, into the JUnit file and into the probe's JSON.
    let body = r#"for a in "$@"; do [ "$a" = -c ] && { echo 9.2.0; exit 0; }; done
echo "$HOME $TMPDIR" >&2
for a in "$@"; do case "$a" in --junitxml=*)
printf '<testsuites><testsuite><testcase name="test_zero"><failure message="AssertionError: %s %s">%s/x.py:3: AssertionError</failure></testcase></testsuite></testsuites>' "$HOME" "$TMPDIR" "$HOME" > "${a#--junitxml=}"
exit 1;; esac; done
printf '{"load_error":"%s %s"}\n' "$HOME" "$TMPDIR""#;
    let fake = script(scratch.path(), "python", body);
    let out = blindhunk(tmp.path(), &["demo", "--runtime", "python", "--json"])
        .env("BLINDHUNK_PYTHON", &fake)
        .output()
        .unwrap();
    let report = String::from_utf8(out.stdout).unwrap();
    for text in [&report, &String::from_utf8_lossy(&out.stderr).into_owned()] {
        assert!(!text.contains("bh-work-"), "{text}");
        assert!(!text.contains(&tmp.path().display().to_string()), "{text}");
    }
    let report: Report = serde_json::from_str(&report).unwrap();
    let remedies: Vec<_> = report
        .observations
        .iter()
        .filter_map(|o| o.remedy.as_deref())
        .collect();
    let load = "fix the fixture source: {scratch}/home {scratch}/tmp";
    assert!(remedies.contains(&load), "{remedies:?}");
    let failure = report
        .observations
        .iter()
        .find_map(|o| o.failures.first())
        .unwrap();
    assert_eq!(failure.location, "{scratch}/home/x.py:3");
    assert_eq!(
        failure.message,
        "AssertionError: {scratch}/home {scratch}/tmp"
    );
}

#[test]
fn flooding_version_probe_is_budget_exhausted_on_stdout() {
    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let fake = script(scratch.path(), "python", "head -c 2000000 /dev/zero");
    let out = blindhunk(tmp.path(), &["demo", "--runtime", "python", "--json"])
        .env("BLINDHUNK_PYTHON", &fake)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let report: Report = serde_json::from_slice(&out.stdout).unwrap();
    let suites: Vec<_> = report
        .observations
        .iter()
        .filter(|o| o.suite.is_some())
        .collect();
    assert_eq!(suites.len(), 9);
    for o in suites {
        assert_eq!(o.error_class, Some(ErrorClass::BudgetExhausted), "{o:?}");
        assert_eq!(o.cap, Some(Cap::Stdout), "{o:?}");
    }
}

/// A temp root whose name JSON, XML and file URLs each spell differently.
fn odd_temp_root(base: &Path) -> PathBuf {
    let tmp = base.join("jos é a&b");
    fs::create_dir(&tmp).unwrap();
    tmp
}

/// Runs `runtime` under `tmp` and returns its report; no spelling of the root may appear.
fn hidden_report(tmp: &Path, runtime: &str, env: &[(&str, &Path)]) -> Report {
    let mut cmd = blindhunk(tmp, &["demo", "--runtime", runtime, "--json"]);
    for (name, value) in env {
        cmd.env(name, value);
    }
    let out = cmd.output().unwrap();
    let report = String::from_utf8(out.stdout).unwrap();
    for text in [&report, &String::from_utf8_lossy(&out.stderr).into_owned()] {
        for needle in ["bh-work-", "jos", "u00e9", "a&b"] {
            assert!(!text.contains(needle), "{needle} in {text}");
        }
    }
    serde_json::from_str(&report).unwrap()
}

fn fake_vitest(dir: &Path, body: &str) -> PathBuf {
    let pkg = dir.join("vitest");
    fs::create_dir(&pkg).unwrap();
    fs::write(pkg.join("package.json"), r#"{"version":"0.0.0-fake"}"#).unwrap();
    fs::write(pkg.join("vitest.mjs"), body).unwrap();
    pkg
}

#[test]
fn escaped_temp_root_never_reaches_the_report() {
    let base = tempfile::tempdir().unwrap();
    let tmp = odd_temp_root(base.path());
    let scratch = tempfile::tempdir().unwrap();
    // The paths are written the way JSON and XML may escape them.
    let body = r#"for a in "$@"; do [ "$a" = -c ] && { echo 9.2.0; exit 0; }; done
echo "$HOME $PWD" >&2
xml() { printf %s "$1" | sed 's/&/\&amp;/g;s/é/\&#233;/g'; }
json() { printf %s "$1" | sed 's/é/\\u00e9/g;s/&/\\u0026/g'; }
h=$(xml "$HOME")
w=$(xml "$PWD")
for a in "$@"; do case "$a" in --junitxml=*)
printf '<testsuites><testsuite><testcase name="t %s"><failure message="AssertionError: %s %s">&gt; assert %s\n%s/x.py:3: AssertionError</failure></testcase></testsuite></testsuites>' "$h" "$h" "$w" "$w" "$w" > "${a#--junitxml=}"
exit 1;; esac; done
printf '{"load_error":"%s %s"}\n' "$(json "$HOME")" "$(json "$PWD")""#;
    let fake = script(scratch.path(), "python", body);
    let report = hidden_report(&tmp, "python", &[("BLINDHUNK_PYTHON", &fake)]);
    let load = "fix the fixture source: {scratch}/home {work}";
    assert!(
        report
            .observations
            .iter()
            .any(|o| o.remedy.as_deref() == Some(load))
    );
    let failure = report
        .observations
        .iter()
        .find_map(|o| o.failures.first())
        .unwrap();
    assert_eq!(failure.test_id, "t {scratch}/home");
    assert_eq!(failure.message, "AssertionError: {scratch}/home {work}");
    assert_eq!(failure.assertion, "{work}");
    assert_eq!(failure.location, "{work}/x.py:3");

    let body = r#"import { writeFileSync } from 'node:fs';
const out = process.argv.find((a) => a.startsWith('--outputFile=')).slice(13);
const both = process.env.HOME + ' ' + process.cwd();
process.stderr.write(both + '\n');
const one = { status: 'failed', title: 't', fullName: 't ' + process.env.HOME,
  failureMessages: ['AssertionError: ' + both + '\n    at ' + process.cwd() + '/tests/retries.test.ts:8:22'] };
const report = { numTotalTests: 1, testResults: [{ name: 'x', status: 'failed', message: '', assertionResults: [one] }] };
writeFileSync(out, JSON.stringify(report).replace(/é/g, '\\u00e9').replace(/&/g, '\\u0026'));
process.exit(1);"#;
    let pkg = fake_vitest(scratch.path(), body);
    let report = hidden_report(&tmp, "typescript", &[("BLINDHUNK_VITEST", &pkg)]);
    let failure = report
        .observations
        .iter()
        .find_map(|o| o.failures.first())
        .unwrap();
    assert_eq!(failure.test_id, "t {scratch}/home");
    assert_eq!(failure.message, "AssertionError: {scratch}/home {work}");
    assert_eq!(failure.location, "tests/retries.test.ts:8");

    // The real runners, whose failing cells carry their own paths.
    for runtime in ["python", "typescript"] {
        let report = hidden_report(&tmp, runtime, &[]);
        assert!(report.expectation.matched, "{runtime}");
    }
}

#[test]
fn version_output_cannot_carry_the_scratch_path() {
    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"for a in "$@"; do [ "$a" = -c ] && { echo "$HOME"; exit 0; }; done
exit 5"#;
    let python = script(scratch.path(), "python", body);
    let node = script(scratch.path(), "node", "echo \"$HOME\"");
    let pkg = fake_vitest(scratch.path(), "");
    for (runtime, env) in [
        ("python", vec![("BLINDHUNK_PYTHON", python.as_path())]),
        (
            "typescript",
            vec![
                ("BLINDHUNK_NODE", node.as_path()),
                ("BLINDHUNK_VITEST", pkg.as_path()),
            ],
        ),
    ] {
        let mut cmd = blindhunk(tmp.path(), &["demo", "--runtime", runtime, "--json"]);
        cmd.envs(env);
        let out = cmd.output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap() + &String::from_utf8_lossy(&out.stderr);
        assert!(!text.contains("bh-work-"), "{text}");
        assert!(text.contains("{scratch}/home"), "{text}");
    }
}
