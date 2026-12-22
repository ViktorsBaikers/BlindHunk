#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

mod support;

use blindhunk_cli::demo;
use blindhunk_cli::fixture::{self, FixtureSource, Source};
use blindhunk_cli::runtime::{self, Runtime, python::Python};
use blindhunk_core::report::{
    CheckStatus, CoverageStatus, ErrorClass, ExitKind, Observation, Report, RuntimeKind, State,
};

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const UV: &str = "uv venv fixtures/retry/python/.venv && uv pip install --python fixtures/retry/python/.venv --require-hashes -r fixtures/retry/python/requirements-dev.txt";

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
    root().join("fixtures/retry/python")
}

fn require_pytest() {
    let python = fixture_dir().join(".venv/bin/python");
    assert!(
        python.is_file(),
        "pytest is not provisioned ({} missing); from {} run: {UV}",
        python.display(),
        root().display()
    );
}

fn demo(runtime: &str, tmp: &Path, extra: &[(&str, &Path)]) -> (Output, Report) {
    demo_args(runtime, tmp, &[], extra)
}

fn demo_args(
    runtime: &str,
    tmp: &Path,
    args: &[&str],
    extra: &[(&str, &Path)],
) -> (Output, Report) {
    let mut cmd = Command::new(BIN);
    cmd.args(["demo", "--runtime", runtime, "--format", "json"])
        .args(args)
        .env("TMPDIR", tmp)
        .env("BLINDHUNK_HOME", tmp.join("home"));
    for (k, v) in extra {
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

fn python_demo() -> (Output, Report) {
    require_pytest();
    let tmp = tempfile::tempdir().unwrap();
    demo("python", tmp.path(), &[])
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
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

#[test]
fn python_matrix_from_junit_matches_prd() {
    require_pytest();
    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let log = scratch.path().join("log");
    let wrapper = script(
        scratch.path(),
        "python",
        &format!(
            "printf '%s\\t%s\\n' \"$(pwd)\" \"$*\" >> {}\nexec {} \"$@\"",
            log.display(),
            fixture_dir().join(".venv/bin/python").display()
        ),
    );
    let (out, report) = demo("python", tmp.path(), &[("BLINDHUNK_PYTHON", &wrapper)]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(report.run.runtime, RuntimeKind::PythonPytest);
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

    let suites: Vec<_> = report
        .observations
        .iter()
        .filter(|o| o.suite.is_some())
        .collect();
    assert_eq!(suites.len(), 9);
    for o in &suites {
        for flag in ["-I", "-B", "-m", "pytest"] {
            assert!(o.argv.iter().any(|a| a == flag), "{:?}", o.argv);
        }
        assert_eq!(o.argv[0], "{python}");
        assert!(
            o.argv.iter().any(|a| a == "--junitxml={work}/junit.xml"),
            "{:?}",
            o.argv
        );
        assert!(
            o.runner_version
                .as_deref()
                .is_some_and(|v| v == "pytest 9.2.0")
        );
    }

    let logged = fs::read_to_string(&log).unwrap();
    let prefix = format!("{}/bh-work-", tmp.path().display());
    let cells: Vec<_> = logged.lines().filter(|l| l.contains("-m pytest")).collect();
    assert_eq!(cells.len(), 9);
    for line in &logged.lines().collect::<Vec<_>>() {
        let (cwd, args) = line.split_once('\t').unwrap();
        assert!(cwd.starts_with(&prefix), "cwd {cwd}");
        assert!(args.starts_with("-I "), "{args}");
    }
    for line in cells {
        assert!(line.contains("-I -B -m pytest") && line.contains("--junitxml="));
        assert!(
            line.contains("-q --no-summary -pno:cacheprovider"),
            "{line}"
        );
    }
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
fn python_stage_verdicts_match_native() {
    let (out, python) = python_demo();
    assert_eq!(out.status.code(), Some(0));
    let tmp = tempfile::tempdir().unwrap();
    let (_, native) = demo("native", tmp.path(), &[]);
    assert_eq!(shape(&python), shape(&native));
    let states: Vec<State> = python.stages.iter().map(|s| s.verdict.state).collect();
    assert_eq!(states, [State::Fail, State::Fail, State::Pass]);
}

#[test]
fn python_variants_match_native() {
    require_pytest();
    let tmp = tempfile::tempdir().unwrap();
    for variant in ["mixed-block", "removed-contract"] {
        let args = ["--variant", variant];
        let (p_out, python) = demo_args("python", tmp.path(), &args, &[]);
        let (n_out, native) = demo_args("native", tmp.path(), &args, &[]);
        assert_eq!(p_out.status.code(), n_out.status.code(), "{variant}");
        assert_eq!(p_out.status.code(), Some(0), "{variant}");
        assert!(python.expectation.matched, "{variant}");
        assert_eq!(shape(&python), shape(&native), "{variant}");
    }
    assert_eq!(bh_work_entries(tmp.path()), 0);
}

#[test]
fn python_coverage_two_of_two() {
    let (_, report) = python_demo();
    for name in ["base", "candidate", "corrected"] {
        let c = report
            .coverage
            .iter()
            .find(|c| c.production == name)
            .unwrap();
        assert_eq!(c.status, CoverageStatus::Measured, "{name}");
        assert_eq!((c.numerator, c.denominator), (Some(2), Some(2)), "{name}");
    }
}

#[test]
fn python_unavailable_is_inconclusive_with_remedy() {
    let cwd = tempfile::tempdir().unwrap();
    let missing = cwd.path().join("no-such-python");
    let out = Command::new(BIN)
        .args(["demo", "--runtime", "python", "--format", "json"])
        .env_clear()
        .env("PATH", "")
        .env("BLINDHUNK_PYTHON", &missing)
        .env("BLINDHUNK_HOME", cwd.path().join("home"))
        .current_dir(cwd.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let report: Report = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report.run.runtime, RuntimeKind::PythonPytest);
    assert_eq!(report.matrix.cells.len(), 9);
    let root = root().display().to_string();
    let check = |remedy: &str| {
        assert!(remedy.contains(UV), "{remedy}");
        assert!(
            remedy.contains(&root) && remedy.contains("BLINDHUNK_PYTHON"),
            "{remedy}"
        );
    };
    for cell in &report.matrix.cells {
        assert_eq!(cell.status, CheckStatus::Inconclusive);
    }
    for o in report.observations.iter().filter(|o| o.suite.is_some()) {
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
        stderr.matches("python runner unavailable").count(),
        1,
        "{stderr}"
    );
    assert_eq!(fs::read_dir(cwd.path()).unwrap().count(), 0);
}

fn run_custom(test_file: &str) -> Observation {
    support::temp_home();
    require_pytest();
    let fx = fixture::load(
        RuntimeKind::PythonPytest,
        "standard",
        &FixtureSource::Embedded,
    )
    .unwrap();
    let suite = Source {
        name: "old".into(),
        path: fx.suite_path.clone(),
        text: test_file.into(),
    };
    runtime::registry(RuntimeKind::PythonPytest).run_suite(&fx, fx.production("base"), &suite)
}

#[test]
fn pytest_zero_tests_is_inconclusive() {
    let obs = run_custom(include_str!("fixtures/python/empty/test_empty.py"));
    assert_eq!(obs.status, CheckStatus::Inconclusive);
    assert_eq!(obs.error_class, Some(ErrorClass::NoTests));
    assert_eq!(obs.tests_collected, 0);
}

#[test]
fn pytest_import_error_is_collection() {
    let obs = run_custom(include_str!(
        "fixtures/python/import_error/test_import_error.py"
    ));
    assert_eq!(obs.status, CheckStatus::Inconclusive);
    assert_eq!(obs.error_class, Some(ErrorClass::Collection));
}

#[test]
fn pytest_type_error_is_non_assertion_failure() {
    let obs = run_custom(include_str!(
        "fixtures/python/type_error/test_type_error.py"
    ));
    assert_eq!(obs.status, CheckStatus::Inconclusive);
    assert_eq!(obs.error_class, Some(ErrorClass::NonAssertionFailure));
    assert_eq!(obs.failing_test_ids, ["test_type_error"]);
    assert!(
        obs.failures[0].message.starts_with("TypeError:"),
        "{:?}",
        obs.failures
    );
}

fn snapshot(dir: &Path, out: &mut Vec<(String, Vec<u8>)>, base: &Path) {
    let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        if e.file_name() == ".venv" {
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
fn python_fixture_byte_identical_after_run() {
    require_pytest();
    let tree = |dir: &Path| {
        let mut files = Vec::new();
        snapshot(dir, &mut files, dir);
        files
    };
    let before = tree(&fixture_dir());
    assert!(before.len() == 14);
    let cwd = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new(BIN)
        .args(["demo", "--runtime", "python", "--format", "json"])
        .env("TMPDIR", tmp.path())
        .env("BLINDHUNK_HOME", tmp.path().join("home"))
        .current_dir(cwd.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(before == tree(&fixture_dir()));
    assert_eq!(fs::read_dir(cwd.path()).unwrap().count(), 0);
}

#[test]
fn truncated_junit_is_malformed_output() {
    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let fake = script(
        scratch.path(),
        "python",
        "for a in \"$@\"; do\n  case \"$a\" in\n    -c) echo 9.2.0; exit 0 ;;\n    --junitxml=*) printf '<testsuites><testsuite tests=\"1\"' > \"${a#--junitxml=}\" ;;\n  esac\ndone\nexit 1",
    );
    let (out, report) = demo("python", tmp.path(), &[("BLINDHUNK_PYTHON", &fake)]);
    assert_eq!(out.status.code(), Some(2));
    let suites: Vec<_> = report
        .observations
        .iter()
        .filter(|o| o.suite.is_some())
        .collect();
    assert_eq!(suites.len(), 9);
    for o in suites {
        assert_eq!(o.status, CheckStatus::Inconclusive);
        assert_eq!(o.error_class, Some(ErrorClass::MalformedOutput));
    }
}

#[test]
fn python_two_runs_same_ids() {
    require_pytest();
    let tmp = tempfile::tempdir().unwrap();
    let run = || {
        let (out, report) = demo("python", tmp.path(), &[]);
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

const FAKE_HEAD: &str = "for a in \"$@\"; do [ \"$a\" = -c ] && { echo 9.2.0; exit 0; }; done\n";

#[test]
fn oversized_junit_is_malformed_output() {
    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let body = format!(
        "{FAKE_HEAD}for a in \"$@\"; do\n  case \"$a\" in --junitxml=*) {{ printf '<testsuites><testsuite><testcase name=\"test_a\"/>'; head -c 17000000 /dev/zero | tr '\\0' ' '; printf '</testsuite></testsuites>'; }} > \"${{a#--junitxml=}}\" ;; esac\ndone\nexit 0"
    );
    let fake = script(scratch.path(), "python", &body);
    let (out, report) = demo("python", tmp.path(), &[("BLINDHUNK_PYTHON", &fake)]);
    assert_eq!(out.status.code(), Some(2));
    let suites: Vec<_> = report
        .observations
        .iter()
        .filter(|o| o.suite.is_some())
        .collect();
    assert_eq!(suites.len(), 9);
    for o in suites {
        assert_eq!(o.error_class, Some(ErrorClass::MalformedOutput), "{o:?}");
    }
}

#[test]
fn pytest_timeout_is_inconclusive_timeout() {
    support::temp_home();
    let scratch = tempfile::tempdir().unwrap();
    let fake = script(scratch.path(), "python", &format!("{FAKE_HEAD}sleep 600"));
    let fx = fixture::load(
        RuntimeKind::PythonPytest,
        "standard",
        &FixtureSource::Embedded,
    )
    .unwrap();
    let rt = Python::with_runner(fake, Duration::from_secs(1));
    let started = Instant::now();
    let obs = rt.run_suite(&fx, fx.production("base"), fx.suite("old"));
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_eq!(obs.status, CheckStatus::Inconclusive);
    assert_eq!(obs.error_class, Some(ErrorClass::Timeout));
    assert_eq!(obs.exit_state.kind, ExitKind::Timeout);
}

#[test]
fn invalid_utf8_junit_is_malformed_output() {
    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let body = format!(
        "{FAKE_HEAD}for a in \"$@\"; do\n  case \"$a\" in --junitxml=*) printf '<testsuites><testsuite><testcase name=\"test_\\377\"/></testsuite></testsuites>' > \"${{a#--junitxml=}}\" ;; esac\ndone\nexit 0"
    );
    let fake = script(scratch.path(), "python", &body);
    let (out, report) = demo("python", tmp.path(), &[("BLINDHUNK_PYTHON", &fake)]);
    assert_eq!(out.status.code(), Some(2));
    let suites: Vec<_> = report
        .observations
        .iter()
        .filter(|o| o.suite.is_some())
        .collect();
    assert_eq!(suites.len(), 9);
    for o in suites {
        assert_eq!(o.error_class, Some(ErrorClass::MalformedOutput), "{o:?}");
    }
}

#[test]
fn a_version_probe_that_times_out_is_a_timeout() {
    support::temp_home();
    let scratch = tempfile::tempdir().unwrap();
    let fake = script(scratch.path(), "python", "sleep 60");
    let fx = fixture::load(
        RuntimeKind::PythonPytest,
        "standard",
        &FixtureSource::Embedded,
    )
    .unwrap();
    let rt = Python::with_runner(fake, Duration::from_secs(1));
    let obs = rt.run_suite(&fx, fx.production("base"), fx.suite("old"));
    assert_eq!(
        obs.error_class,
        Some(ErrorClass::Timeout),
        "{:?}",
        obs.remedy
    );
}

#[test]
fn an_unwritable_journal_names_the_directory_and_the_variable() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join("data")).unwrap();
    fs::write(home.join("data/journal"), "not a directory").unwrap();
    let (_, report) = demo("python", tmp.path(), &[]);
    let dir = home.join("data/journal").display().to_string();
    for o in &report.observations {
        let remedy = o.remedy.as_deref().unwrap_or_default();
        assert!(
            remedy.contains(&dir) && remedy.contains("BLINDHUNK_HOME"),
            "{remedy}"
        );
        assert!(!remedy.contains("uv venv"), "{remedy}");
    }
}

/// Whatever ends a session before its last test is never a conclusive result, at exit 1 as at 0.
#[test]
fn an_early_stop_of_pytest_is_never_conclusive() {
    let run = |first: &str, stop: &str| {
        let obs = run_custom(&format!(
            "import pytest\nfrom _pytest.outcomes import Exit\n\n\nclass Mine(Exit):\n    pass\n\n\ndef test_a():\n    assert {first}\n\n\ndef test_b(request):\n    {stop}\n\n\ndef test_c():\n    assert True\n"
        ));
        (obs.status, obs.error_class)
    };
    let early = |class| (CheckStatus::Inconclusive, Some(class));
    // A test that prints pytest's summary heading does not hide the banner of an early stop.
    let heading = "print(\"=== short test summary info ===\")";
    for stop in [
        "pytest.exit(\"x\", returncode=1)",
        "raise Mine(\"x\", returncode=1)",
        "request.session.shouldfail = \"enough\"",
        // What `-x` and `--maxfail` set.
        "request.config.option.maxfail = 1\n    assert 0",
        &format!("{heading}\n    pytest.exit(\"x\", returncode=1)"),
        &format!("{heading}\n    request.session.shouldfail = \"enough\"\n    assert 0"),
    ] {
        assert_eq!(run("0 == 1", stop), early(ErrorClass::Protocol), "{stop}");
    }
    // Printed after pytest's capture ended, so it follows the final stats line.
    let late = run(
        "0 == 1",
        "request.session.shouldfail = \"enough\"\n    import atexit\n    atexit.register(print, \"cleanup done in 0.01s\")",
    );
    assert_eq!(late, early(ErrorClass::Protocol));
    // The last test fails with a message that ends as a banner does.
    let banner = run_custom("def test_a():\n    raise AssertionError(\"diff:\\n!!! x !!!\")\n");
    assert_eq!(
        (banner.status, banner.error_class),
        (CheckStatus::Fail, None)
    );
    let own = run("0 == 0", "raise Mine(\"x\", returncode=0)");
    assert_eq!(own, early(ErrorClass::Protocol));
    // pytest ends this one with exit 2.
    let stopped = run("0 == 1", "request.session.shouldstop = \"enough\"");
    assert_eq!(stopped, early(ErrorClass::Collection));
    // A reason of several lines makes a banner of several lines.
    let long = run("0 == 1", "request.session.shouldfail = \"one\\ntwo\"");
    assert_eq!(long, early(ErrorClass::Protocol));
    for honest in [
        "print(\"!!! warning\")\n    assert 0",
        // On CI pytest would repeat the whole message in its summary, which `--no-summary` drops.
        "import os\n    os.environ[\"CI\"] = \"1\"\n    raise AssertionError(\"diff:\\n! changed\\nend!\")",
    ] {
        assert_eq!(run("0 == 1", honest), (CheckStatus::Fail, None), "{honest}");
    }
}

#[test]
fn each_failed_subtest_counts_under_its_test() {
    let obs = run_custom(
        "import unittest\n\n\nclass TestS(unittest.TestCase):\n    def test_two(self):\n        for i in (1, 2, 3):\n            with self.subTest(i=i):\n                self.assertEqual(i, 3)\n\n\ndef test_fixture(subtests):\n    for i in (1, 2, 0):\n        with subtests.test(i=i):\n            assert i == 0\n",
    );
    let (two, fixture) = ("TestS.test_two", "test_fixture");
    // The failure pytest adds for the test whose `subtests` failed is not one of them.
    assert_eq!(obs.failing_test_ids, [two, two, fixture, fixture]);
    assert_eq!((obs.tests_failed, obs.tests_collected), (4, 4));
    assert_eq!((obs.status, obs.error_class), (CheckStatus::Fail, None));
}

/// A stage that keeps a failing test but loses one of its failures is told, although pytest adds a
/// failure of its own for a test whose subtests failed.
#[test]
fn a_dropped_assert_or_subtest_is_a_lost_test() {
    support::temp_home();
    require_pytest();
    let kind = RuntimeKind::PythonPytest;
    let mut fx = fixture::load(kind, "standard", &FixtureSource::Embedded).unwrap();
    let old = "\n\nimport unittest\n\n\ndef test_later(subtests):\n    with subtests.test(i=0):\n        assert retries(0) == 0\n    assert retries(0) == 0\n\n\nclass TestMove(unittest.TestCase):\n    def test_move(self):\n        for i in (1, 2):\n            with self.subTest(i=i):\n                self.assertEqual(retries(0), 0)\n";
    let fewer = "\n\ndef test_later(subtests):\n    with subtests.test(i=0):\n        assert retries(0) == 0\n\n\nclass TestMove:\n    def test_move(self, subtests):\n        with subtests.test(i=1):\n            assert retries(0) == 0\n";
    for suite in &mut fx.suites {
        let added = if suite.name == "candidate" {
            fewer
        } else {
            old
        };
        suite.text.push_str(added);
    }
    let expected = fixture::load_expected(kind, &FixtureSource::Embedded).unwrap();
    let opts = demo::Options {
        runtime: kind,
        stages: vec![demo::StageKind::Broken],
        variant: "standard".into(),
    };
    let report = demo::run_with(&*runtime::registry(kind), &fx, &expected, &opts).unwrap();
    let stage = &report.stages[0];
    let findings = stage.findings.iter().map(|f| f.message.as_str());
    let checks = stage.checks.iter().filter_map(|c| c.remedy.as_deref());
    let said: Vec<&str> = findings.chain(checks).collect();
    for id in ["test_later", "TestMove.test_move"] {
        let lost = format!("test {id} lost protection");
        assert!(said.iter().any(|s| s.starts_with(&lost)), "{id}: {said:?}");
    }
}

/// INV-001: no start of the user's interpreter may write into its environment.
#[test]
fn a_run_writes_no_bytecode_into_the_environment() {
    require_pytest();
    let tmp = tempfile::tempdir().unwrap();
    let venv = tmp.path().join("venv");
    let sh = |script: &str| {
        let run = Command::new("sh")
            .args(["-ec", script, "sh"])
            .args([fixture_dir().join(".venv"), venv.clone()])
            .output()
            .unwrap();
        assert!(run.status.success(), "{script}");
        let mut lines: Vec<String> = String::from_utf8_lossy(&run.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        lines.sort();
        lines
    };
    sh("cp -a \"$1\" \"$2\"; find \"$2\" -name __pycache__ -prune -exec rm -rf {} +");
    let before = sh("find \"$2\"");
    let python = venv.join("bin/python");
    let (out, _) = demo("python", tmp.path(), &[("BLINDHUNK_PYTHON", &python)]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(sh("find \"$2\""), before);
}

#[test]
fn tests_with_one_name_keep_their_class_in_the_id() {
    let obs = run_custom(
        "class TestA:\n    def test_zero(self):\n        assert 0\n\n\nclass TestB:\n    class TestC:\n        def test_zero(self):\n            assert 0\n\n\ndef test_zero():\n    assert 0\n",
    );
    let want = ["TestA.test_zero", "TestB.TestC.test_zero", "test_zero"];
    assert_eq!(obs.failing_test_ids, want);
    assert_eq!(obs.failures[0].test_id, want[0]);
}
