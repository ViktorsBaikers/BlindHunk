#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

mod support;

use blindhunk_cli::fixture::{self, FixtureSource, Source};
use blindhunk_cli::runtime::{self, Runtime, typescript::Typescript};
use blindhunk_core::report::{
    CheckStatus, CoverageStatus, ErrorClass, ExitKind, Observation, Report, RuntimeKind, State,
};

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const NPM: &str = "npm ci --prefix fixtures/retry/typescript";
const REASON: &str = "coverage is not measured for the typescript runtime in M01";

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

fn fixture_dir() -> PathBuf {
    root().join("fixtures/retry/typescript")
}

fn require_vitest() {
    let vitest = fixture_dir().join("node_modules/vitest/vitest.mjs");
    assert!(
        vitest.is_file(),
        "vitest is not provisioned ({} missing); from {} run: {NPM}",
        vitest.display(),
        root().display()
    );
}

fn demo(runtime: &str, tmp: &Path, args: &[&str], env: &[(&str, &Path)]) -> (Output, Report) {
    let mut cmd = Command::new(BIN);
    cmd.args(["demo", "--runtime", runtime, "--format", "json"])
        .args(args)
        .env("TMPDIR", tmp)
        .env("BLINDHUNK_HOME", tmp.join("home"));
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn blindhunk");
    let report = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not a report: {e}\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out, report)
}

fn typescript_demo() -> (Output, Report) {
    require_vitest();
    let tmp = tempfile::tempdir().unwrap();
    demo("typescript", tmp.path(), &[], &[])
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn real_node() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("node"))
        .find(|p| p.is_file())
        .expect("node on PATH")
}

/// A vitest package directory whose `vitest.mjs` is `body`, run by the real node.
fn fake_vitest(dir: &Path, body: &str) -> PathBuf {
    let pkg = dir.join("fake-vitest");
    fs::create_dir(&pkg).unwrap();
    fs::write(pkg.join("package.json"), r#"{"version":"0.0.0-fake"}"#).unwrap();
    fs::write(
        pkg.join("vitest.mjs"),
        format!(
            "import {{ writeFileSync }} from 'node:fs';\nconst out = process.argv.find((a) => a.startsWith('--outputFile=')).slice(13);\n{body}\n"
        ),
    )
    .unwrap();
    pkg
}

fn bh_work_entries(dir: &Path) -> usize {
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

fn suite_observations(report: &Report) -> Vec<&Observation> {
    report
        .observations
        .iter()
        .filter(|o| o.suite.is_some())
        .collect()
}

#[test]
fn typescript_matrix_from_vitest_json_matches_prd() {
    require_vitest();
    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let log = scratch.path().join("log");
    let wrapper = script(
        scratch.path(),
        "node",
        &format!(
            "printf '%s\\t%s\\n' \"$(pwd)\" \"$*\" >> {}\nexec {} \"$@\"",
            log.display(),
            real_node().display()
        ),
    );
    let (out, report) = demo(
        "typescript",
        tmp.path(),
        &[],
        &[("BLINDHUNK_NODE", &wrapper)],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(report.run.runtime, RuntimeKind::TypescriptVitest);
    let observed: Vec<_> = report
        .matrix
        .cells
        .iter()
        .map(|c| {
            (
                c.cell_id.as_str(),
                c.passed,
                c.total,
                c.failing_test_ids
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    let expected: Vec<_> = MATRIX
        .iter()
        .map(|(i, p, t, f)| (*i, *p, *t, f.to_vec()))
        .collect();
    assert_eq!(observed, expected);
    assert!(report.expectation.matched);

    let suites = suite_observations(&report);
    assert_eq!(suites.len(), 9);
    for o in &suites {
        assert_eq!(o.argv[0], "{node}");
        assert_eq!(o.argv[1], "{vitest}/vitest.mjs");
        for flag in [
            "run",
            "--globals",
            "--reporter=json",
            "--outputFile={work}/vitest.json",
        ] {
            assert!(o.argv.iter().any(|a| a == flag), "{:?}", o.argv);
        }
        let root_at = o.argv.iter().position(|a| a == "--root").unwrap();
        assert_eq!(o.argv[root_at + 1], "{work}");
        assert_eq!(o.runner_version.as_deref(), Some("vitest 5.1.2"));
    }

    let zero = suites
        .iter()
        .find(|o| o.check_id == "cell:old@candidate")
        .unwrap();
    let [failure] = zero.failures.as_slice() else {
        panic!("{:?}", zero.failures)
    };
    assert_eq!(failure.test_id, "test_zero");
    assert_eq!(failure.location, "tests/retries.test.ts:8");
    assert_eq!(failure.assertion, "expect(retries(0)).toBe(0)");
    assert_eq!(
        failure.message,
        "AssertionError: expected 3 to be +0 // Object.is equality"
    );

    let logged = fs::read_to_string(&log).unwrap();
    let prefix = format!("{}/bh-work-", tmp.path().display());
    for line in logged.lines() {
        let (cwd, _) = line.split_once('\t').unwrap();
        assert!(cwd.starts_with(&prefix), "cwd {cwd}");
    }
    let cells = logged.lines().filter(|l| l.contains("vitest.mjs run"));
    assert_eq!(cells.count(), 9);
    assert!(logged.lines().any(|l| l.ends_with("\t--version")));
    assert!(logged.lines().any(|l| l.contains("probe.mjs")));
    assert_eq!(bh_work_entries(tmp.path()), 0);
}

fn shape(r: &Report) -> Vec<String> {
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

#[test]
fn typescript_findings_match_native() {
    let (out, typescript) = typescript_demo();
    assert_eq!(out.status.code(), Some(0));
    let tmp = tempfile::tempdir().unwrap();
    let (_, native) = demo("native", tmp.path(), &[], &[]);
    assert_eq!(shape(&typescript), shape(&native));
    let states: Vec<State> = typescript.stages.iter().map(|s| s.verdict.state).collect();
    assert_eq!(states, [State::Fail, State::Fail, State::Pass]);
}

#[test]
fn typescript_variants_match_native() {
    require_vitest();
    let tmp = tempfile::tempdir().unwrap();
    for variant in ["mixed-block", "removed-contract"] {
        let args = ["--variant", variant];
        let (t_out, ts) = demo("typescript", tmp.path(), &args, &[]);
        let (n_out, native) = demo("native", tmp.path(), &args, &[]);
        assert_eq!(t_out.status.code(), n_out.status.code(), "{variant}");
        assert_eq!(t_out.status.code(), Some(0), "{variant}");
        assert!(ts.expectation.matched, "{variant}");
        assert_eq!(shape(&ts), shape(&native), "{variant}");
    }
    assert_eq!(bh_work_entries(tmp.path()), 0);
}

#[test]
fn typescript_coverage_unavailable_with_reason() {
    let (_, report) = typescript_demo();
    assert_eq!(report.coverage.len(), 3);
    for name in ["base", "candidate", "corrected"] {
        let c = report
            .coverage
            .iter()
            .find(|c| c.production == name)
            .unwrap();
        assert_eq!(c.status, CoverageStatus::Unavailable, "{name}");
        assert_eq!(c.reason.as_deref(), Some(REASON), "{name}");
        assert_eq!((c.numerator, c.denominator), (None, None), "{name}");
    }
}

#[test]
fn typescript_unavailable_is_inconclusive_with_remedy() {
    let cwd = tempfile::tempdir().unwrap();
    let missing = cwd.path().join("no-such-node");
    let out = Command::new(BIN)
        .args(["demo", "--runtime", "typescript", "--format", "json"])
        .env_clear()
        .env("PATH", "")
        .env("BLINDHUNK_NODE", &missing)
        .env("BLINDHUNK_HOME", cwd.path().join("home"))
        .current_dir(cwd.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let report: Report = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report.run.runtime, RuntimeKind::TypescriptVitest);
    assert_eq!(report.matrix.cells.len(), 9);
    let root = root().display().to_string();
    let check = |remedy: &str| {
        assert_eq!(remedy.matches(NPM).count(), 1, "{remedy}");
        assert!(
            remedy.contains(&root)
                && remedy.contains("BLINDHUNK_NODE")
                && remedy.contains("BLINDHUNK_VITEST"),
            "{remedy}"
        );
    };
    for cell in &report.matrix.cells {
        assert_eq!(cell.status, CheckStatus::Inconclusive);
    }
    for o in suite_observations(&report) {
        assert_eq!(o.error_class, Some(ErrorClass::RunnerUnavailable));
        check(o.remedy.as_deref().unwrap());
    }
    assert_eq!(report.demo_verdict.state, State::Inconclusive);
    let reasons: Vec<_> = report
        .demo_verdict
        .reasons
        .iter()
        .filter_map(|r| r.remedy.as_deref())
        .collect();
    assert!(!reasons.is_empty());
    reasons.into_iter().for_each(check);
    let stderr = String::from_utf8_lossy(&out.stderr);
    check(&stderr);
    assert_eq!(
        stderr.matches("typescript runner unavailable").count(),
        1,
        "{stderr}"
    );
    assert_eq!(fs::read_dir(cwd.path()).unwrap().count(), 0);
}

fn run_custom(test_file: &str) -> Observation {
    support::temp_home();
    require_vitest();
    let fx = fixture::load(
        RuntimeKind::TypescriptVitest,
        "standard",
        &FixtureSource::Embedded,
    )
    .unwrap();
    let suite = Source {
        name: "old".into(),
        path: fx.suite_path.clone(),
        text: test_file.into(),
    };
    runtime::registry(RuntimeKind::TypescriptVitest).run_suite(&fx, fx.production("base"), &suite)
}

#[test]
fn vitest_zero_tests_is_inconclusive() {
    let obs = run_custom("// a suite file that declares no tests\n");
    assert_eq!(obs.status, CheckStatus::Inconclusive);
    assert_eq!(obs.error_class, Some(ErrorClass::NoTests));
    assert_eq!(obs.tests_collected, 0);
}

#[test]
fn vitest_import_error_is_collection() {
    let obs = run_custom(include_str!(
        "fixtures/typescript/import_error/broken.test.ts"
    ));
    assert_eq!(obs.status, CheckStatus::Inconclusive);
    assert_eq!(obs.error_class, Some(ErrorClass::Collection));
}

#[test]
fn vitest_type_error_is_non_assertion_failure() {
    let obs = run_custom(include_str!(
        "fixtures/typescript/type_error/type_error.test.ts"
    ));
    assert_eq!(obs.status, CheckStatus::Inconclusive);
    assert_eq!(obs.error_class, Some(ErrorClass::NonAssertionFailure));
    assert_eq!(obs.failing_test_ids, ["test_type_error"]);
    assert!(
        obs.failures[0].message.starts_with("TypeError:"),
        "{:?}",
        obs.failures
    );
    assert!(!obs.failures[0].message.contains('\n'));
}

fn snapshot(dir: &Path, out: &mut Vec<(String, Vec<u8>)>, base: &Path) {
    let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        if e.file_name() == "node_modules" {
            continue;
        }
        let path = e.path();
        if path.is_dir() {
            snapshot(&path, out, base);
        } else {
            let rel = path.strip_prefix(base).unwrap().display().to_string();
            out.push((rel, fs::read(&path).unwrap()));
        }
    }
}

#[test]
fn typescript_fixture_byte_identical_after_run() {
    require_vitest();
    let tree = |dir: &Path| {
        let mut files = Vec::new();
        snapshot(dir, &mut files, dir);
        files
    };
    let before = tree(&fixture_dir());
    assert_eq!(before.len(), 14);
    let cwd = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new(BIN)
        .args(["demo", "--runtime", "typescript", "--format", "json"])
        .env("TMPDIR", tmp.path())
        .env("BLINDHUNK_HOME", tmp.path().join("home"))
        .current_dir(cwd.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(before == tree(&fixture_dir()));
    assert_eq!(fs::read_dir(cwd.path()).unwrap().count(), 0);
}

fn assert_all_cells(report: &Report, class: ErrorClass) {
    let suites = suite_observations(report);
    assert_eq!(suites.len(), 9);
    for o in suites {
        assert_eq!(o.status, CheckStatus::Inconclusive);
        assert_eq!(o.error_class, Some(class), "{o:?}");
    }
}

const PASSING: &str = r#"{"numTotalTests":1,"testResults":[{"name":"x","status":"passed","message":"","assertionResults":[{"status":"passed","title":"t","fullName":"t","failureMessages":[]}]}]}"#;

fn fake_run_in(scratch: &Path, body: &str) -> (Output, Report) {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = fake_vitest(scratch, body);
    demo("typescript", tmp.path(), &[], &[("BLINDHUNK_VITEST", &pkg)])
}

fn fake_run(body: &str) -> (Output, Report) {
    fake_run_in(tempfile::tempdir().unwrap().path(), body)
}

#[test]
fn malformed_vitest_json_is_malformed_output() {
    let (out, report) = fake_run("writeFileSync(out, '{\"numTotalTests\":');\nprocess.exit(1);");
    assert_eq!(out.status.code(), Some(2));
    assert_all_cells(&report, ErrorClass::MalformedOutput);
}

#[test]
fn oversized_vitest_json_is_malformed_output() {
    // A valid report followed by whitespace past the cap: only the size check can reject it.
    let (out, report) = fake_run(&format!(
        "writeFileSync(out, '{PASSING}' + ' '.repeat(17000000));"
    ));
    assert_eq!(out.status.code(), Some(2));
    assert_all_cells(&report, ErrorClass::MalformedOutput);
}

#[test]
fn invalid_utf8_vitest_json_is_malformed_output() {
    // The bad byte sits inside a string of an otherwise valid report; lossy decoding would accept it.
    let (head, tail) = PASSING.split_once("\"title\":\"t\"").unwrap();
    let (out, report) = fake_run(&format!(
        "writeFileSync(out, Buffer.concat([Buffer.from('{head}\"title\":\"'), Buffer.from([0xff]), Buffer.from('\"{tail}')]));"
    ));
    assert_eq!(out.status.code(), Some(2));
    assert_all_cells(&report, ErrorClass::MalformedOutput);
}

#[test]
fn vitest_total_mismatch_is_protocol() {
    let lying = PASSING.replace("\"numTotalTests\":1", "\"numTotalTests\":2");
    let (out, report) = fake_run(&format!("writeFileSync(out, '{lying}');"));
    assert_eq!(out.status.code(), Some(2));
    assert_all_cells(&report, ErrorClass::Protocol);
}

#[test]
fn vitest_file_level_failure_is_non_assertion() {
    // An ordinary assertion failure, but the file also failed outside any test (a hook).
    let hook = r#"{"numTotalTests":1,"testResults":[{"name":"x","status":"failed","message":"Error: afterAll hook failed","assertionResults":[{"status":"failed","title":"t","fullName":"t","failureMessages":["AssertionError: expected 1 to be 2"]}]}]}"#;
    let (out, report) = fake_run(&format!("writeFileSync(out, '{hook}');\nprocess.exit(1);"));
    assert_eq!(out.status.code(), Some(2));
    assert_all_cells(&report, ErrorClass::NonAssertionFailure);
}

#[test]
fn malformed_report_names_its_cause() {
    let scratch = tempfile::tempdir().unwrap();
    let root = root().display().to_string();
    // The last line mentions the work dir, the node_modules dir, the checkout root and the node dir.
    let (out, report) = fake_run_in(
        scratch.path(),
        &format!(
            "const modules = process.argv[1].split('/').slice(0, -2).join('/');\nconst nodeDir = process.execPath.split('/').slice(0, -1).join('/');\nprocess.stderr.write('noise\\nfatal: exploded in ' + process.cwd() + '/x ' + modules + '/@vitest/runner/a.js {root}/b.js ' + nodeDir + '/node\\n');\nwriteFileSync(out, '{{');\nprocess.exit(1);"
        ),
    );
    assert_all_cells(&report, ErrorClass::MalformedOutput);
    for o in suite_observations(&report) {
        let remedy = o.remedy.as_deref().unwrap();
        assert!(
            remedy.contains(
                "fatal: exploded in {work}/x {node_modules}/@vitest/runner/a.js {root}/b.js "
            ),
            "{remedy}"
        );
        assert!(
            !remedy.contains("bh-work-") && !remedy.contains("noise"),
            "{remedy}"
        );
    }
    let raw = String::from_utf8(out.stdout).unwrap();
    let node_dir = real_node().parent().unwrap().display().to_string();
    let modules = scratch.path().display().to_string();
    for needle in [root, modules, node_dir] {
        assert!(!raw.contains(&needle), "report leaks {needle}");
    }
}

#[test]
fn protocol_cause_is_bounded() {
    let (_, report) = fake_run(
        "process.stderr.write('\\u00e9'.repeat(500) + '\\n');\nwriteFileSync(out, '{');\nprocess.exit(1);",
    );
    let prefix = "vitest report is missing, oversized or malformed: ";
    for o in suite_observations(&report) {
        let remedy = o.remedy.as_deref().unwrap();
        assert_eq!(remedy, format!("{prefix}{}", "\u{e9}".repeat(200)));
    }
}

#[test]
fn vitest_sees_only_the_sanitized_env() {
    let scratch = tempfile::tempdir().unwrap();
    let dump = scratch.path().join("env.json");
    let (_, report) = fake_run_in(
        scratch.path(),
        &format!(
            "writeFileSync({dump:?}, JSON.stringify(process.env));\nwriteFileSync(out, '{PASSING}');"
        ),
    );
    assert_eq!(report.matrix.cells.len(), 9);
    let env: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(&fs::read(&dump).unwrap()).unwrap();
    let keys: Vec<_> = env.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "CI",
            "HOME",
            "LANG",
            "NO_COLOR",
            "PATH",
            "TMPDIR",
            "TZ",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
            "XDG_STATE_HOME"
        ]
    );
    assert_ne!(env["HOME"], env["TMPDIR"]);
    assert!(env["HOME"].contains("/bh-work-"), "{}", env["HOME"]);
    assert!(env["TMPDIR"].contains("/bh-work-"), "{}", env["TMPDIR"]);
    assert!(env["PATH"].ends_with(":/usr/bin:/bin"), "{}", env["PATH"]);
    let fixed = [
        ("LANG", "C.UTF-8"),
        ("TZ", "UTC"),
        ("NO_COLOR", "1"),
        ("CI", "1"),
    ];
    for (k, v) in fixed {
        assert_eq!(env[k], v, "{k}");
    }
}

#[test]
fn vitest_timeout_is_inconclusive_timeout() {
    support::temp_home();
    let scratch = tempfile::tempdir().unwrap();
    let fake = script(
        scratch.path(),
        "node",
        "[ \"$1\" = --version ] && { echo v26.15.1; exit 0; }\nsleep 600",
    );
    let pkg = fake_vitest(scratch.path(), "");
    let fx = fixture::load(
        RuntimeKind::TypescriptVitest,
        "standard",
        &FixtureSource::Embedded,
    )
    .unwrap();
    let rt = Typescript::with_runner(fake, pkg, Duration::from_secs(1));
    let started = Instant::now();
    let obs = rt.run_suite(&fx, fx.production("base"), fx.suite("old"));
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_eq!(obs.status, CheckStatus::Inconclusive);
    assert_eq!(obs.error_class, Some(ErrorClass::Timeout));
    assert_eq!(obs.exit_state.kind, ExitKind::Timeout);
}

#[test]
fn typescript_two_runs_same_ids() {
    require_vitest();
    let tmp = tempfile::tempdir().unwrap();
    let run = || {
        let (out, report) = demo("typescript", tmp.path(), &[], &[]);
        assert_eq!(out.status.code(), Some(0));
        (String::from_utf8(out.stdout).unwrap(), report)
    };
    let ((raw_a, a), (_, b)) = (run(), run());
    let ids = |r: &Report| -> Vec<String> {
        r.stages
            .iter()
            .flat_map(|s| s.findings.iter().map(|f| f.id.clone()))
            .collect()
    };
    assert!(!ids(&a).is_empty());
    assert_eq!(ids(&a), ids(&b));
    let (tmp_root, root) = (
        tmp.path().display().to_string(),
        root().display().to_string(),
    );
    for needle in [tmp_root.as_str(), "bh-work-", "/tmp", root.as_str()] {
        assert!(!raw_a.contains(needle), "report leaks {needle}");
    }
    assert_eq!(bh_work_entries(tmp.path()), 0);
}

/// Stale embeds are loud: every fixture file on disk, bar provisioned and manifest-only files,
/// must be in the embedded table. Fails after a file is added without `build.rs` rerunning.
#[test]
fn embedded_fixtures_equal_disk() {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeSet<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let skipped = name.starts_with('.')
                || name == "node_modules"
                || ["package.json", "package-lock.json", "requirements-dev.txt"]
                    .contains(&name.as_str());
            if skipped {
                continue;
            }
            let rel = format!("{prefix}{name}");
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), &format!("{rel}/"), out);
            } else {
                out.insert(rel);
            }
        }
    }
    let mut disk = BTreeSet::new();
    walk(&root().join("fixtures/retry"), "", &mut disk);
    let embedded: BTreeSet<String> = fixture::embedded()
        .iter()
        .map(|(path, _)| path.to_string())
        .collect();
    assert!(disk.contains("typescript/probe.mjs"));
    assert_eq!(
        embedded, disk,
        "embedded table is stale: `touch crates/blindhunk-cli/build.rs` and rebuild"
    );
}

#[test]
fn a_version_probe_that_times_out_is_a_timeout() {
    support::temp_home();
    let scratch = tempfile::tempdir().unwrap();
    let fake = script(scratch.path(), "node", "sleep 60");
    let pkg = fake_vitest(scratch.path(), "");
    let fx = fixture::load(
        RuntimeKind::TypescriptVitest,
        "standard",
        &FixtureSource::Embedded,
    )
    .unwrap();
    let rt = Typescript::with_runner(fake, pkg, Duration::from_secs(1));
    let obs = rt.run_suite(&fx, fx.production("base"), fx.suite("old"));
    assert_eq!(
        obs.error_class,
        Some(ErrorClass::Timeout),
        "{:?}",
        obs.remedy
    );
}

/// `bail` leaves the tests it did not reach `pending`; a test cannot end the process.
#[test]
fn an_early_stop_of_vitest_is_never_conclusive() {
    let run = |head: &str, stop: &str| {
        let obs = run_custom(&format!(
            "import {{ vi }} from 'vitest'\n{head}\ntest('a', () => {{ expect(0).toBe(1) }})\ntest('b', () => {{ {stop} }})\ntest('c', () => {{}})\n"
        ));
        assert_eq!(obs.status, CheckStatus::Inconclusive, "{head}{stop}");
        obs.error_class
    };
    let bail = run("vi.setConfig({ bail: 1 })", "");
    assert_eq!(bail, Some(ErrorClass::Protocol));
    let exit = run("", "process.exit(0)");
    assert_eq!(exit, Some(ErrorClass::NonAssertionFailure));
}
