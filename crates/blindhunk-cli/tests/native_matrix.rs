use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use blindhunk_cli::cli::Format;
use blindhunk_cli::demo::{self, Options, StageKind};
use blindhunk_cli::fixture::{self, FixtureSource};
use blindhunk_cli::runtime::{self, ProbeResult, Runtime};
use blindhunk_core::report::{CheckStatus, Observation, Report, RuntimeKind, State};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");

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

fn native_json(mut cmd: Command) -> (Output, Report) {
    let out = cmd
        .args(["demo", "--runtime", "native", "--format", "json"])
        .output()
        .expect("spawn blindhunk");
    let report = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not a report: {e}\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out, report)
}

fn demo_report() -> Report {
    let (out, report) = native_json(Command::new(BIN));
    assert_eq!(out.status.code(), Some(0));
    report
}

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/retry/native")
}

#[test]
fn matrix_matches_prd_table() {
    let report = demo_report();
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
        .map(|(id, p, t, f)| (*id, *p, *t, f.to_vec()))
        .collect();
    assert_eq!(observed, expected);
    assert!(report.expectation.matched && report.expectation.mismatches.is_empty());
    assert_eq!(report.process_exit_code, 0);
    let obs = report
        .observations
        .iter()
        .find(|o| o.check_id == "cell:old@candidate")
        .unwrap();
    assert_eq!(obs.failures.len(), 1);
    let f = &obs.failures[0];
    assert_eq!(
        (f.test_id.as_str(), f.assertion.as_str()),
        ("test_zero", "retries(0) == 0")
    );
    assert_eq!(
        (f.message.as_str(), f.location.as_str()),
        ("3 == 0", "tests/retries.bhxt:2")
    );
}

#[test]
fn stages_reference_cells() {
    let report = demo_report();
    let ids: Vec<_> = report.stages.iter().map(|s| s.stage.as_str()).collect();
    assert_eq!(ids, ["broken", "code-only", "restored"]);
    let cell_ids = |name: &str| -> Vec<&str> {
        let stage = report.stages.iter().find(|s| s.stage == name).unwrap();
        stage.cell_ids.iter().map(String::as_str).collect()
    };
    let tail = ["old@base", "old@candidate", "old@corrected"];
    assert_eq!(
        cell_ids("broken"),
        [&["candidate@candidate", "candidate@base"][..], &tail].concat()
    );
    assert_eq!(
        cell_ids("code-only"),
        [
            &[
                "candidate@corrected",
                "candidate@candidate",
                "candidate@base"
            ][..],
            &tail
        ]
        .concat()
    );
    assert_eq!(
        cell_ids("restored"),
        [
            &["restored@corrected", "restored@candidate", "restored@base"][..],
            &tail
        ]
        .concat()
    );
    for stage in &report.stages {
        assert_eq!(stage.verdict.state, State::Inconclusive, "{}", stage.stage);
        let check = stage
            .checks
            .iter()
            .find(|c| c.check_id == format!("analysis:{}", stage.stage));
        let check = check.expect("analysis check");
        assert!(check.required && check.status == CheckStatus::NotRun && check.remedy.is_some());
        for id in &stage.cell_ids {
            assert!(report.matrix.cells.iter().any(|c| &c.cell_id == id), "{id}");
        }
    }
}

#[test]
fn stage_flags_are_deduplicated_in_canonical_order() {
    let out = Command::new(BIN)
        .args([
            "demo", "--json", "--stage", "restored", "--stage", "broken", "--stage", "restored",
        ])
        .output()
        .unwrap();
    let report: Report = serde_json::from_slice(&out.stdout).unwrap();
    let stages: Vec<_> = report.stages.iter().map(|s| s.stage.as_str()).collect();
    assert_eq!(stages, ["broken", "restored"]);
    assert_eq!(
        report.run.selected_checks,
        ["stage:broken", "stage:restored"]
    );
}

#[test]
fn runtime_label_native_builtin() {
    let (_, report) = native_json(Command::new(BIN));
    assert_eq!(report.run.runtime, RuntimeKind::NativeBuiltin);
    let raw: Value = serde_json::from_slice(&native_json(Command::new(BIN)).0.stdout).unwrap();
    assert_eq!(raw["run"]["runtime"], "native-builtin");
    assert_eq!(
        raw["run"]["containment_note"],
        blindhunk_core::report::CONTAINMENT_NOTE
    );
}

#[test]
fn offline_empty_path_exit_zero() {
    let mut cmd = Command::new(BIN);
    cmd.env_clear().env("PATH", "");
    let (out, report) = native_json(cmd);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(report.run.runtime, RuntimeKind::NativeBuiltin);
}

#[test]
fn unshare_no_network_exit_zero() {
    let unshare = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join("unshare"))
        .find(|p| p.is_file());
    let probe = unshare
        .as_ref()
        .map(|u| Command::new(u).args(["-rn", "true"]).output());
    let Some(unshare) = unshare.filter(|_| matches!(&probe, Some(Ok(o)) if o.status.success()))
    else {
        eprintln!(
            "NOT-RUN: `unshare -rn true` failed or unshare is missing ({probe:?}); the structural scan alone gates AC-012"
        );
        return;
    };
    let out = Command::new(unshare)
        .args([
            "-rn",
            "--",
            BIN,
            "demo",
            "--runtime",
            "native",
            "--format",
            "json",
        ])
        .env_clear()
        .env("PATH", "")
        .output()
        .expect("spawn unshare");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Report = serde_json::from_slice(&out.stdout).expect("report");
    assert_eq!(report.run.runtime, RuntimeKind::NativeBuiltin);
    assert!(report.expectation.matched);
    eprintln!("RUN: unshare -rn demo exited 0");
}

#[test]
fn coverage_two_of_two_base_candidate() {
    let report = demo_report();
    for name in ["base", "candidate"] {
        let c = report
            .coverage
            .iter()
            .find(|c| c.production == name)
            .expect(name);
        assert_eq!((c.numerator, c.denominator), (Some(2), Some(2)), "{name}");
        assert_eq!(
            serde_json::to_value(c).unwrap()["unit"],
            "executable body lines"
        );
    }
}

#[test]
fn stdout_single_json_document() {
    let out = Command::new(BIN)
        .args(["demo", "--runtime", "native", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let docs: Vec<Value> = serde_json::Deserializer::from_slice(&out.stdout)
        .into_iter::<Value>()
        .collect::<Result<_, _>>()
        .expect("valid json stream");
    assert_eq!(docs.len(), 1);
    assert!(docs[0]["matrix"]["cells"].is_array());
}

#[test]
fn embedded_fixture_equals_disk() {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let rel = format!("{prefix}/{name}");
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), &rel, out);
            } else {
                out.insert(rel, fs::read(entry.path()).unwrap());
            }
        }
    }
    let mut disk = BTreeMap::new();
    walk(&fixture_root(), "native", &mut disk);
    let embedded: BTreeMap<String, Vec<u8>> = fixture::embedded()
        .iter()
        .filter(|(path, _)| path.starts_with("native/"))
        .map(|(path, bytes)| (path.to_string(), bytes.to_vec()))
        .collect();
    assert!(!disk.is_empty());
    assert_eq!(
        embedded.keys().collect::<Vec<_>>(),
        disk.keys().collect::<Vec<_>>()
    );
    assert!(embedded == disk, "embedded bytes differ from disk");
}

#[test]
fn variant_overlay_replaces_candidate_and_contracts() {
    let load = |variant| {
        fixture::load(
            RuntimeKind::NativeBuiltin,
            variant,
            &FixtureSource::Embedded,
        )
        .unwrap()
    };
    let standard = load("standard");
    let mixed = load("mixed-block");
    let removed = load("removed-contract");
    let overlay = fs::read_to_string(
        fixture_root().join("variants/mixed-block/production/candidate/retries.bhx"),
    )
    .unwrap();
    assert_eq!(mixed.production("candidate").text, overlay);
    assert_ne!(standard.production("candidate").text, overlay);
    assert_eq!(
        mixed.production("base").text,
        standard.production("base").text
    );
    assert_eq!(standard.contracts.len(), 1);
    assert_eq!(mixed.contracts.len(), 1);
    assert!(removed.contracts.is_empty());
    assert_eq!(
        removed.production("candidate").text,
        standard.production("candidate").text
    );
    assert!(fixture::load(RuntimeKind::NativeBuiltin, "nope", &FixtureSource::Embedded).is_err());
}

struct Cancelling;

impl Runtime for Cancelling {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::NativeBuiltin
    }
    fn run_suite(
        &self,
        _: &fixture::Fixture,
        production: &fixture::Source,
        suite: &fixture::Source,
    ) -> Observation {
        runtime::cancelled(&production.name, Some(&suite.name))
    }
    fn probe(
        &self,
        _: &fixture::Fixture,
        production: &fixture::Source,
        inputs: &[Vec<Value>],
    ) -> ProbeResult {
        runtime::cancelled_probe(&production.name, inputs.len())
    }
}

#[test]
fn cancelled_verdict_prints_nothing_and_exits_130() {
    let fx = fixture::load(
        RuntimeKind::NativeBuiltin,
        "standard",
        &FixtureSource::Embedded,
    )
    .unwrap();
    let opts = Options {
        runtime: RuntimeKind::NativeBuiltin,
        stages: StageKind::ALL.to_vec(),
        variant: "standard".into(),
    };
    let expected =
        fixture::load_expected(RuntimeKind::NativeBuiltin, &FixtureSource::Embedded).unwrap();
    let report = demo::run_with(&Cancelling, &fx, &expected, &opts).unwrap();
    assert!(
        report
            .matrix
            .cells
            .iter()
            .all(|c| c.status == CheckStatus::Cancelled)
    );
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = blindhunk_cli::emit(&report, Format::Json, &mut out, &mut err);
    assert_eq!(code, 130);
    assert!(out.is_empty());
    assert_eq!(
        String::from_utf8(err).unwrap(),
        "cancelled; 9 cells not run\n"
    );
}

fn run_against(expected_text: &str) -> Report {
    let fx = fixture::load(
        RuntimeKind::NativeBuiltin,
        "standard",
        &FixtureSource::Embedded,
    )
    .unwrap();
    let mut expected =
        fixture::load_expected(RuntimeKind::NativeBuiltin, &FixtureSource::Embedded).unwrap();
    expected.text = expected_text.to_owned();
    let opts = Options {
        runtime: RuntimeKind::NativeBuiltin,
        stages: StageKind::ALL.to_vec(),
        variant: "standard".into(),
    };
    demo::run_with(
        &*runtime::registry(RuntimeKind::NativeBuiltin),
        &fx,
        &expected,
        &opts,
    )
    .unwrap()
}

fn expected_text() -> String {
    fixture::load_expected(RuntimeKind::NativeBuiltin, &FixtureSource::Embedded)
        .unwrap()
        .text
}

#[test]
fn expectation_requires_equal_cell_sets() {
    let report = run_against("cells = []\n");
    assert!(!report.expectation.matched);
    assert_eq!(report.expectation.mismatches.len(), 9);
    assert_eq!(report.process_exit_code, 1);

    let renamed = expected_text().replacen("cell = \"old@base\"", "cell = \"old@nowhere\"", 1);
    let report = run_against(&renamed);
    let ids: Vec<_> = report
        .expectation
        .mismatches
        .iter()
        .map(|m| (m.id.as_str(), m.expected.as_str(), m.observed.as_str()))
        .collect();
    assert_eq!(
        ids,
        [
            ("old@nowhere", "6/6", "missing"),
            ("old@base", "no expectation", "6/6")
        ]
    );
    assert_eq!(report.demo_verdict.state, State::Fail);
    assert_eq!(report.process_exit_code, 1);

    let truncated = expected_text().replacen(
        "[[cells]]\ncell = \"old@base\"\npassed = 6\ntotal = 6\nfailing = []\n",
        "",
        1,
    );
    assert_ne!(truncated, expected_text());
    let report = run_against(&truncated);
    assert!(!report.expectation.matched && report.process_exit_code == 1);
}
