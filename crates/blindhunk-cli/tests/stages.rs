use std::path::Path;
use std::process::{Command, Output};

use blindhunk_cli::cli::Format;
use blindhunk_cli::demo::diff;
use blindhunk_cli::demo::{self, Options, StageKind};
use blindhunk_cli::fixture::{self, Case, Fixture, FixtureSource, Source};
use blindhunk_cli::runtime::{self, ProbeResult, Runtime};
use blindhunk_core::report::{
    Certainty, CheckStatus, ErrorClass, Finding, MismatchKind, ReasonCode, Report, RuntimeKind,
    Severity, Stage, State,
};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const NATIVE: RuntimeKind = RuntimeKind::NativeBuiltin;

fn demo_out(extra: &[&str]) -> (Output, Report) {
    let out = Command::new(BIN)
        .args(["demo", "--runtime", "native", "--format", "json"])
        .args(extra)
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

fn report() -> Report {
    let (out, report) = demo_out(&[]);
    assert_eq!(out.status.code(), Some(0));
    report
}

fn stage<'a>(report: &'a Report, name: &str) -> &'a Stage {
    report.stages.iter().find(|s| s.stage == name).expect(name)
}

fn rules(stage: &Stage) -> Vec<(&str, &str, Option<&str>)> {
    stage
        .findings
        .iter()
        .map(|f| {
            let case = f.witness.as_ref().map(|w| w.case_id.as_str());
            let certainty = match f.certainty {
                blindhunk_core::report::Certainty::Confirmed => "confirmed",
                blindhunk_core::report::Certainty::Observed => "observed",
                _ => "other",
            };
            (f.rule.as_str(), certainty, case)
        })
        .collect()
}

fn finding<'a>(stage: &'a Stage, rule: &str) -> &'a Finding {
    stage
        .findings
        .iter()
        .find(|f| f.rule == rule)
        .unwrap_or_else(|| panic!("{rule} in {}", stage.stage))
}

#[test]
fn broken_stage_fail_with_three_findings() {
    let report = report();
    let broken = stage(&report, "broken");
    assert_eq!(
        (broken.verdict.state, broken.verdict.exit_code),
        (State::Fail, 1)
    );
    assert_eq!(
        rules(broken),
        [
            ("BH.BEHAVIOR.PRESERVE", "confirmed", Some("retry-zero")),
            ("BH.BEHAVIOR.INTENDED", "confirmed", Some("retry-nine")),
            ("BH.TESTS.PROTECTION_LOSS", "confirmed", Some("retry-zero")),
        ]
    );
    let preserve = finding(broken, "BH.BEHAVIOR.PRESERVE");
    let w = preserve.witness.as_ref().unwrap();
    assert_eq!(
        (&w.args, &w.base, &w.candidate, &w.reverted),
        (
            &vec![Value::from(0)],
            &Value::from(0),
            &Value::from(3),
            &Value::from(0)
        )
    );
    assert_eq!(w.input_domain, "nonnegative integer or null");
    assert_eq!(
        (preserve.location.path.as_str(), preserve.location.line),
        ("src/retries.bhx", 2)
    );
    let loss = finding(broken, "BH.TESTS.PROTECTION_LOSS");
    let diff = loss.test_diff.as_deref().unwrap();
    assert!(diff.contains("-test test_zero: retries(0) == 0"), "{diff}");
    assert!(
        diff.contains("+test test_zero: 0 <= retries(0) <= 5"),
        "{diff}"
    );
    assert_eq!(
        loss.failing_assertion.as_ref().unwrap().test_id,
        "test_zero"
    );
    let intended = finding(broken, "BH.BEHAVIOR.INTENDED");
    let w = intended.witness.as_ref().unwrap();
    assert_eq!(
        (&w.args, &w.base, &w.candidate),
        (&vec![Value::from(9)], &Value::from(9), &Value::from(5))
    );
    assert_eq!(intended.requirement_ids, ["retry-cap-five"]);
    assert!(broken.verdict.blocking.contains(&preserve.id));
    assert!(broken.verdict.blocking.contains(&loss.id));
    assert!(!broken.verdict.blocking.contains(&intended.id));
}

#[test]
fn findings_carry_every_req006_field() {
    let report = report();
    let value = serde_json::to_value(&report).unwrap();
    let mut seen = 0;
    for stage in value["stages"].as_array().unwrap() {
        for f in stage["findings"].as_array().unwrap() {
            seen += 1;
            for key in [
                "witness",
                "location",
                "test_diff",
                "failing_assertion",
                "rollback",
                "reproduce",
            ] {
                assert!(!f[key].is_null(), "{} {key}", f["rule"]);
            }
            let argv: Vec<&str> = f["reproduce"]["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap())
                .collect();
            assert_eq!(
                argv,
                [
                    "blindhunk",
                    "demo",
                    "--runtime",
                    "native",
                    "--stage",
                    stage["stage"].as_str().unwrap(),
                    "--variant",
                    "standard",
                    "--format",
                    "json"
                ]
            );
            assert!(f["location"]["line"].as_u64().unwrap() >= 1);
        }
    }
    assert_eq!(seen, 3 + 2 + 1);
    let broken = stage(&report, "broken");
    let preserve = finding(broken, "BH.BEHAVIOR.PRESERVE");
    assert_eq!(
        preserve.evidence_ids,
        [
            "probe:base",
            "probe:candidate",
            "probe:candidate-revert-1",
            "cell:old@candidate"
        ]
    );
    let loss = finding(broken, "BH.TESTS.PROTECTION_LOSS");
    assert_eq!(
        (loss.location.path.as_str(), loss.location.line),
        ("tests/retries.bhxt", 2)
    );
    let rb = preserve.rollback.as_ref().unwrap();
    assert_eq!(rb.unit, "src/retries.bhx:2");
    assert_eq!(rb.reverted_outputs.len(), 1);
    let r = &rb.reverted_outputs[0];
    assert_eq!(
        (r.case_id.as_str(), &r.args, &r.candidate, &r.reverted),
        (
            "retry-zero",
            &vec![Value::from(0)],
            &Value::from(3),
            &Value::from(0)
        )
    );
    assert!(rb.violated_requirement_ids.is_empty());
    let a = preserve.failing_assertion.as_ref().unwrap();
    assert_eq!(
        (
            a.test_id.as_str(),
            a.suite.as_str(),
            a.production.as_str(),
            a.assertion.as_str()
        ),
        ("test_zero", "old", "candidate", "retries(0) == 0")
    );
    assert_eq!(a.message, "3 == 0");
    let intended = finding(broken, "BH.BEHAVIOR.INTENDED");
    let rb = intended.rollback.as_ref().unwrap();
    assert_eq!(
        intended.evidence_ids,
        [
            "probe:base",
            "probe:candidate",
            "probe:candidate-revert-2",
            "cell:candidate@base"
        ]
    );
    assert_eq!(rb.unit, "src/retries.bhx:3");
    assert_eq!(rb.violated_requirement_ids, ["retry-cap-five"]);
    assert_eq!(
        intended.failing_assertion.as_ref().unwrap().test_id,
        "test_nine"
    );
    // One judgment keeps its fingerprint across stages.
    let restored = stage(&report, "restored");
    assert_eq!(finding(restored, "BH.BEHAVIOR.INTENDED").id, intended.id);
}

#[test]
fn code_only_fail_protection_loss_only() {
    let report = report();
    let code_only = stage(&report, "code-only");
    assert_eq!(
        (code_only.verdict.state, code_only.verdict.exit_code),
        (State::Fail, 1)
    );
    assert_eq!(
        rules(code_only),
        [
            ("BH.BEHAVIOR.INTENDED", "confirmed", Some("retry-nine")),
            ("BH.TESTS.PROTECTION_LOSS", "confirmed", Some("retry-zero")),
        ]
    );
    let loss = finding(code_only, "BH.TESTS.PROTECTION_LOSS");
    assert!(
        loss.evidence_ids
            .contains(&"cell:candidate@candidate".to_owned())
    );
    let cell = report
        .matrix
        .cells
        .iter()
        .find(|c| c.cell_id == "candidate@candidate")
        .unwrap();
    assert_eq!((cell.passed, cell.total), (7, 7));
    assert_eq!(code_only.verdict.blocking, std::slice::from_ref(&loss.id));
    let broken = stage(&report, "broken");
    assert_eq!(loss.id, finding(broken, "BH.TESTS.PROTECTION_LOSS").id);
}

#[test]
fn restored_pass_catches_reinjected_zero() {
    let report = report();
    let restored = stage(&report, "restored");
    assert_eq!(
        (restored.verdict.state, restored.verdict.exit_code),
        (State::Pass, 0)
    );
    assert!(restored.verdict.blocking.is_empty());
    assert_eq!(
        rules(restored),
        [("BH.BEHAVIOR.INTENDED", "confirmed", Some("retry-nine"))]
    );
    let cell = report
        .matrix
        .cells
        .iter()
        .find(|c| c.cell_id == "restored@candidate")
        .unwrap();
    assert_eq!(cell.failing_test_ids, ["test_zero"]);
}

#[test]
fn demo_exit_zero_while_broken_fails() {
    let (out, report) = demo_out(&["--stage", "broken"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(report.process_exit_code, 0);
    assert!(report.expectation.matched);
    let broken = stage(&report, "broken");
    assert_eq!(
        (broken.verdict.state, broken.verdict.exit_code),
        (State::Fail, 1)
    );
}

#[test]
fn report_validates_against_checked_in_schema() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/report.v1.schema.json");
    let schema: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let validator = jsonschema::draft202012::options().build(&schema).unwrap();
    let raw = Command::new(BIN)
        .args(["demo", "--runtime", "native", "--json"])
        .output()
        .expect("spawn blindhunk");
    assert_eq!(raw.status.code(), Some(0), "{raw:?}");
    let raw: Value = serde_json::from_slice(&raw.stdout).expect("stdout is JSON");
    for instance in [raw, serde_json::to_value(report()).unwrap()] {
        let errors: Vec<String> = validator
            .iter_errors(&instance)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{errors:#?}");
    }
}

#[test]
fn run_declares_trusted_local_containment() {
    let value = serde_json::to_value(report()).unwrap();
    assert_eq!(value["run"]["trust_tier"], "trusted-local");
    assert!(
        value["run"]["containment_note"]
            .as_str()
            .unwrap()
            .contains("not hostile-code containment")
    );
}

struct Fake {
    inner: Box<dyn Runtime>,
    inconclusive_cell: Option<&'static str>,
    failing_probe: Option<&'static str>,
    tweak_probe: Option<(&'static str, Tweak)>,
    cancel: bool,
}

#[derive(Clone, Copy)]
enum Tweak {
    /// Fewer outputs than probe inputs.
    Short,
    /// The output for this input is missing and the probe is inconclusive.
    Missing(i64),
}

fn fake() -> Fake {
    Fake {
        inner: runtime::registry(NATIVE),
        inconclusive_cell: None,
        failing_probe: None,
        tweak_probe: None,
        cancel: false,
    }
}

impl Runtime for Fake {
    fn kind(&self) -> RuntimeKind {
        NATIVE
    }
    fn run_suite(
        &self,
        fx: &Fixture,
        production: &Source,
        suite: &Source,
    ) -> blindhunk_core::report::Observation {
        let id = format!("{}@{}", suite.name, production.name);
        if self.cancel {
            runtime::cancelled(&production.name, Some(&suite.name))
        } else if self.inconclusive_cell == Some(id.as_str()) {
            runtime::unavailable(
                &production.name,
                Some(&suite.name),
                NATIVE,
                "fake runner down",
            )
        } else {
            self.inner.run_suite(fx, production, suite)
        }
    }
    fn probe(&self, fx: &Fixture, production: &Source, inputs: &[Vec<Value>]) -> ProbeResult {
        if self.cancel {
            runtime::cancelled_probe(&production.name, inputs.len())
        } else if self.failing_probe == Some(production.name.as_str()) {
            runtime::unavailable_probe(&production.name, inputs.len(), NATIVE, "fake probe down")
        } else {
            let mut result = self.inner.probe(fx, production, inputs);
            match self.tweak_probe {
                Some((name, Tweak::Short)) if name == production.name => {
                    result.outputs.truncate(3);
                }
                Some((name, Tweak::Missing(arg))) if name == production.name => {
                    let at = inputs
                        .iter()
                        .position(|a| a == &[Value::from(arg)])
                        .unwrap();
                    result.outputs[at] = None;
                    let obs = &mut result.observation;
                    obs.error_class = Some(ErrorClass::NonAssertionFailure);
                    (obs.status, obs.error_class) = obs.derive_status();
                }
                _ => {}
            }
            result
        }
    }
}

fn expected_text() -> String {
    fixture::load_expected(NATIVE, &FixtureSource::Embedded)
        .unwrap()
        .text
}

/// Re-serialized expected file after `f` edits its `[[stages]]` array.
fn edit_expected(f: impl FnOnce(&mut Vec<toml::Value>)) -> String {
    let mut doc: toml::Table = expected_text().parse().unwrap();
    f(doc["stages"].as_array_mut().unwrap());
    toml::to_string(&doc).unwrap()
}

/// The standard-variant entry for `name`: the one without a `variant` key.
fn standard<'a>(stages: &'a mut [toml::Value], name: &str) -> &'a mut toml::Table {
    stages
        .iter_mut()
        .filter_map(toml::Value::as_table_mut)
        .find(|t| !t.contains_key("variant") && t["stage"].as_str() == Some(name))
        .unwrap()
}

fn findings(stage: &mut toml::Table) -> &mut Vec<toml::Value> {
    stage.get_mut("findings").unwrap().as_array_mut().unwrap()
}

fn set(table: &mut toml::Table, key: &str, value: &str) {
    table.insert(key.into(), value.into());
}

fn finding_entry(rule: &str, certainty: &str, case_id: &str) -> toml::Value {
    let mut t = toml::Table::new();
    set(&mut t, "rule", rule);
    set(&mut t, "certainty", certainty);
    set(&mut t, "case_id", case_id);
    toml::Value::Table(t)
}

fn run_fake(rt: &Fake, expected_text: &str) -> Report {
    let fx = fixture::load(NATIVE, "standard", &FixtureSource::Embedded).unwrap();
    run_fixture(fx, rt, expected_text)
}

fn run_fixture(fx: Fixture, rt: &Fake, expected_text: &str) -> Report {
    let mut expected = fixture::load_expected(NATIVE, &FixtureSource::Embedded).unwrap();
    expected.text = expected_text.to_owned();
    let opts = Options {
        runtime: NATIVE,
        stages: StageKind::ALL.to_vec(),
        variant: "standard".into(),
    };
    demo::run_with(rt, &fx, &expected, &opts).unwrap()
}

fn reason(report: &Report, check_id: &str) -> Option<ReasonCode> {
    report
        .demo_verdict
        .reasons
        .iter()
        .find(|r| r.check_id.as_deref() == Some(check_id))
        .map(|r| r.code)
}

#[test]
fn expectation_status_rule_table() {
    let expected = expected_text();
    let candidate_down = Fake {
        inconclusive_cell: Some("candidate@candidate"),
        ..fake()
    };
    // (expected FAIL, observed INCONCLUSIVE) -> inconclusive
    let r = run_fake(&candidate_down, &expected);
    assert_eq!(stage(&r, "code-only").verdict.state, State::Inconclusive);
    assert_eq!(
        reason(&r, "expect:stage:code-only"),
        Some(ReasonCode::RequiredCheckUnknown)
    );
    // (INCONCLUSIVE, INCONCLUSIVE) -> pass
    let inconclusive = edit_expected(|s| set(standard(s, "code-only"), "state", "INCONCLUSIVE"));
    let r = run_fake(&candidate_down, &inconclusive);
    assert_eq!(reason(&r, "expect:stage:code-only"), None);
    assert!(
        r.expectation
            .mismatches
            .iter()
            .all(|m| m.kind != MismatchKind::Stage || m.id != "code-only")
    );
    // (FAIL, PASS) -> fail
    let want_fail = edit_expected(|s| set(standard(s, "restored"), "state", "FAIL"));
    let r = run_fake(&fake(), &want_fail);
    assert_eq!(
        reason(&r, "expect:stage:restored"),
        Some(ReasonCode::RequiredCheckFailed)
    );
    let m = r
        .expectation
        .mismatches
        .iter()
        .find(|m| m.id == "restored")
        .unwrap();
    assert_eq!((m.expected.as_str(), m.observed.as_str()), ("FAIL", "PASS"));
    assert_eq!(r.process_exit_code, 1);
    // observed CANCELLED -> cancelled
    let r = run_fake(
        &Fake {
            cancel: true,
            ..fake()
        },
        &expected,
    );
    assert_eq!(stage(&r, "broken").verdict.state, State::Cancelled);
    assert_eq!(
        reason(&r, "expect:stage:broken"),
        Some(ReasonCode::CheckCancelled)
    );
    // finding sets: equal -> pass, different -> fail
    let r = run_fake(&fake(), &expected);
    assert_eq!(reason(&r, "expect:findings:restored"), None);
    let wrong = edit_expected(|s| {
        let f = findings(standard(s, "restored"))[0].as_table_mut().unwrap();
        set(f, "case_id", "retry-zero");
    });
    let r = run_fake(&fake(), &wrong);
    assert_eq!(
        reason(&r, "expect:findings:restored"),
        Some(ReasonCode::RequiredCheckFailed)
    );
}

#[test]
fn stage_inconclusive_when_evidence_cell_inconclusive() {
    let rt = Fake {
        inconclusive_cell: Some("restored@candidate"),
        ..fake()
    };
    let r = run_fake(&rt, &expected_text());
    let restored = stage(&r, "restored");
    assert_eq!(restored.verdict.state, State::Inconclusive);
    let check = restored
        .checks
        .iter()
        .find(|c| c.check_id == "cell:restored@candidate")
        .unwrap();
    assert!(check.required && check.status == CheckStatus::Inconclusive);
    assert!(
        restored
            .verdict
            .unknown_checks
            .contains(&"cell:restored@candidate".to_owned())
    );
}

#[test]
fn failed_probe_is_inconclusive_check_without_finding() {
    let rt = Fake {
        failing_probe: Some("candidate"),
        ..fake()
    };
    let r = run_fake(&rt, &expected_text());
    let broken = stage(&r, "broken");
    let check = broken
        .checks
        .iter()
        .find(|c| c.check_id == "probe:candidate")
        .unwrap();
    assert!(check.required && check.status == CheckStatus::Inconclusive);
    assert_eq!(check.error_class, Some(ErrorClass::RunnerUnavailable));
    assert!(broken.findings.is_empty(), "{:?}", broken.findings);
    assert_eq!(broken.verdict.state, State::Inconclusive);
}

#[test]
fn cancelled_observations_render_nothing_and_exit_130() {
    let r = run_fake(
        &Fake {
            cancel: true,
            ..fake()
        },
        &expected_text(),
    );
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = blindhunk_cli::emit(&r, Format::Json, &mut out, &mut err);
    assert_eq!(code, 130);
    assert!(out.is_empty());
    assert_eq!(
        String::from_utf8(err).unwrap(),
        "cancelled; 9 cells not run\n"
    );
}

fn check_status(stage: &Stage, id: &str) -> CheckStatus {
    stage
        .checks
        .iter()
        .find(|c| c.check_id == id)
        .expect(id)
        .status
}

#[test]
fn contract_check_fails_on_broken_and_passes_on_corrected() {
    let report = report();
    for (name, want) in [
        ("broken", CheckStatus::Fail),
        ("code-only", CheckStatus::Pass),
        ("restored", CheckStatus::Pass),
    ] {
        let stage = stage(&report, name);
        assert_eq!(check_status(stage, "contract:retry-zero"), want, "{name}");
        assert_eq!(
            check_status(stage, "requirement:retry-nine"),
            CheckStatus::Pass,
            "{name}"
        );
    }
}

#[test]
fn missing_unit_revert_output_derives_no_finding() {
    let rt = Fake {
        failing_probe: Some("candidate-revert-1"),
        ..fake()
    };
    let r = run_fake(&rt, &expected_text());
    let broken = stage(&r, "broken");
    assert!(
        broken
            .findings
            .iter()
            .all(|f| f.rule != "BH.BEHAVIOR.PRESERVE"),
        "{:?}",
        broken.findings
    );
    assert_ne!(broken.verdict.state, State::Pass);
    assert_eq!(
        check_status(broken, "probe:candidate-revert-1"),
        CheckStatus::Inconclusive
    );
}

fn with_candidate(text: &str) -> Fixture {
    let mut fx = fixture::load(NATIVE, "standard", &FixtureSource::Embedded).unwrap();
    fx.productions
        .iter_mut()
        .find(|p| p.name == "candidate")
        .unwrap()
        .text = text.to_owned();
    fx
}

#[test]
fn whole_change_fallback_when_no_single_unit_isolates() {
    let base = "fn retries(value)\nlet a = if value == null then 3 else value\nlet b = a\nb\n";
    let candidate = "fn retries(value)\nlet a = value or 3\nlet b = a or 3\nb\n";
    let mut fx = with_candidate(candidate);
    fx.productions
        .iter_mut()
        .find(|p| p.name == "base")
        .unwrap()
        .text = base.to_owned();
    let r = run_fixture(fx, &fake(), "cells = []\n");
    let preserve = finding(stage(&r, "broken"), "BH.BEHAVIOR.PRESERVE");
    let rb = preserve.rollback.as_ref().unwrap();
    assert!(rb.unit.ends_with("(whole change)"), "{}", rb.unit);
    assert_eq!(preserve.witness.as_ref().unwrap().reverted, Value::from(0));
}

#[test]
fn protection_loss_is_observed_when_candidate_diverges_at_several_inputs() {
    let candidate =
        "fn retries(value)\nlet count = if value == 1 then 2 else (value or 3)\nmin(count, 5)\n";
    let r = run_fixture(with_candidate(candidate), &fake(), "cells = []\n");
    let broken = stage(&r, "broken");
    let loss = finding(broken, "BH.TESTS.PROTECTION_LOSS");
    assert_eq!(loss.certainty, Certainty::Observed);
    assert_eq!(loss.severity, Severity::Warning);
    assert!(!broken.verdict.blocking.contains(&loss.id));
    let check = broken
        .checks
        .iter()
        .find(|c| c.check_id == "protection:test_zero")
        .unwrap();
    assert!(check.required && check.status == CheckStatus::Inconclusive);
    assert_eq!(check.error_class, Some(ErrorClass::AmbiguousOracle));
    assert!(check.remedy.is_some());
    let by_case = |case: &str| {
        broken
            .findings
            .iter()
            .find(|f| {
                f.rule == "BH.BEHAVIOR.PRESERVE" && f.witness.as_ref().unwrap().case_id == case
            })
            .unwrap()
    };
    let zero = by_case("retry-zero");
    assert_eq!(zero.certainty, Certainty::Confirmed);
    assert_eq!(
        zero.failing_assertion.as_ref().unwrap().test_id,
        "test_zero"
    );
    let one = by_case("input-[1]");
    assert_eq!(one.certainty, Certainty::Observed);
    assert_eq!(one.failing_assertion.as_ref().unwrap().test_id, "test_one");
}

#[test]
fn short_probe_output_is_missing_not_a_panic() {
    let rt = Fake {
        tweak_probe: Some(("candidate", Tweak::Short)),
        ..fake()
    };
    let r = run_fake(&rt, &expected_text());
    let broken = stage(&r, "broken");
    assert_eq!(
        check_status(broken, "probe:candidate"),
        CheckStatus::Inconclusive
    );
    assert!(broken.findings.is_empty(), "{:?}", broken.findings);
}

#[test]
fn partial_probe_keeps_the_other_inputs() {
    let rt = Fake {
        tweak_probe: Some(("candidate", Tweak::Missing(9))),
        ..fake()
    };
    let r = run_fake(&rt, &expected_text());
    let broken = stage(&r, "broken");
    assert_eq!(
        check_status(broken, "probe:candidate"),
        CheckStatus::Inconclusive
    );
    let rules: Vec<_> = broken.findings.iter().map(|f| f.rule.as_str()).collect();
    assert!(rules.contains(&"BH.BEHAVIOR.PRESERVE"), "{rules:?}");
    assert!(!rules.contains(&"BH.BEHAVIOR.INTENDED"), "{rules:?}");
}

fn case(id: &str, arg: i64, expect: i64) -> Case {
    Case {
        case_id: id.into(),
        args: vec![Value::from(arg)],
        expect: Value::from(expect),
    }
}

#[test]
fn requirement_violation_without_contract_is_confirmed_regression() {
    let mut fx = fixture::load(NATIVE, "standard", &FixtureSource::Embedded).unwrap();
    fx.contracts.clear();
    fx.requirements.cases.push(case("retry-zero-floor", 0, 1));
    let r = run_fixture(fx, &fake(), "cells = []\n");
    let preserve = finding(stage(&r, "broken"), "BH.BEHAVIOR.PRESERVE");
    assert_eq!(preserve.certainty, Certainty::Confirmed);
    assert_eq!(preserve.requirement_ids, ["retry-cap-five"]);
    assert_eq!(
        preserve.repair.actions[0],
        "make retries(0) == 1; reverting src/retries.bhx:2 gives 0"
    );
    assert!(
        preserve.message.contains("violating requirement"),
        "{}",
        preserve.message
    );
    assert!(stage(&r, "broken").verdict.blocking.contains(&preserve.id));
}

#[test]
fn conflicting_oracles_are_ambiguous_not_confirmed() {
    let mut fx = fixture::load(NATIVE, "standard", &FixtureSource::Embedded).unwrap();
    fx.requirements.cases.push(case("retry-zero-three", 0, 3));
    let r = run_fixture(fx, &fake(), "cells = []\n");
    let broken = stage(&r, "broken");
    let preserve = finding(broken, "BH.BEHAVIOR.PRESERVE");
    assert_eq!(preserve.certainty, Certainty::Observed);
    assert!(!broken.verdict.blocking.contains(&preserve.id));
    let check = broken
        .checks
        .iter()
        .find(|c| c.check_id == "oracle:retry-zero-three")
        .unwrap();
    assert_eq!(check.status, CheckStatus::Inconclusive);
    assert_eq!(check.error_class, Some(ErrorClass::AmbiguousOracle));
    let remedy = check.remedy.as_deref().unwrap();
    assert!(
        remedy.contains("retry-preserve-zero") && remedy.contains("retry-cap-five"),
        "{remedy}"
    );
}

#[test]
fn expectation_sets_are_exact_and_strict() {
    // Observed superset of the expected finding set.
    let superset = edit_expected(|s| {
        findings(standard(s, "broken")).pop();
    });
    let r = run_fake(&fake(), &superset);
    assert_eq!(
        reason(&r, "expect:findings:broken"),
        Some(ReasonCode::RequiredCheckFailed)
    );
    assert!(
        r.expectation
            .mismatches
            .iter()
            .any(|m| m.kind == MismatchKind::Finding && m.id == "broken")
    );
    // An expected finding the stage does not have.
    let absent = edit_expected(|s| {
        findings(standard(s, "restored")).push(finding_entry(
            "BH.BEHAVIOR.PRESERVE",
            "confirmed",
            "retry-zero",
        ));
    });
    let r = run_fake(&fake(), &absent);
    assert_eq!(
        reason(&r, "expect:findings:restored"),
        Some(ReasonCode::RequiredCheckFailed)
    );
    // A certainty-only difference.
    let certainty = edit_expected(|s| {
        let f = findings(standard(s, "broken"))[0].as_table_mut().unwrap();
        set(f, "certainty", "observed");
    });
    let r = run_fake(&fake(), &certainty);
    assert_eq!(
        reason(&r, "expect:findings:broken"),
        Some(ReasonCode::RequiredCheckFailed)
    );
    // A selected stage without an expectation fails.
    let missing = edit_expected(|s| {
        let at = s
            .iter()
            .position(|v| {
                v.get("stage").and_then(|n| n.as_str()) == Some("restored")
                    && v.get("variant").is_none()
            })
            .unwrap();
        s.remove(at);
    });
    let r = run_fake(&fake(), &missing);
    assert_eq!(
        reason(&r, "expect:stage:restored"),
        Some(ReasonCode::RequiredCheckFailed)
    );
    let m = r
        .expectation
        .mismatches
        .iter()
        .find(|m| m.id == "restored")
        .unwrap();
    assert_eq!(
        (m.kind, m.expected.as_str()),
        (MismatchKind::Stage, "no expectation")
    );
    // Unknown fields and unknown stage names are rejected.
    for bad in [
        edit_expected(|s| {
            standard(s, "restored").insert("stat".into(), 1.into());
        }),
        edit_expected(|s| set(standard(s, "restored"), "stage", "nope")),
    ] {
        let fx = fixture::load(NATIVE, "standard", &FixtureSource::Embedded).unwrap();
        let mut src = fixture::load_expected(NATIVE, &FixtureSource::Embedded).unwrap();
        src.text = bad;
        let opts = Options {
            runtime: NATIVE,
            stages: StageKind::ALL.to_vec(),
            variant: "standard".into(),
        };
        assert!(demo::run_with(&fake(), &fx, &src, &opts).is_err());
    }
}

#[test]
fn deletion_only_hunk_line_stays_in_file() {
    let source = |text: &str| Source {
        name: "candidate".into(),
        path: "p".into(),
        text: text.into(),
    };
    let units = diff::rollback_units(&source("a\nb\nc\n"), &source("a\nb\n"), "src/x");
    assert_eq!(units.len(), 1);
    assert_eq!(units[0].line, 2);
    let units = diff::rollback_units(&source("a\nb\n"), &source(""), "src/x");
    assert_eq!(units[0].line, 1);
}

#[test]
fn protection_loss_is_not_confirmed_when_a_diverging_input_has_no_output() {
    let candidate =
        "fn retries(value)\nlet count = if value == 2 then 4 else (value or 3)\nmin(count, 5)\n";
    let rt = Fake {
        tweak_probe: Some(("candidate", Tweak::Missing(2))),
        ..fake()
    };
    let r = run_fixture(with_candidate(candidate), &rt, "cells = []\n");
    let broken = stage(&r, "broken");
    let loss = finding(broken, "BH.TESTS.PROTECTION_LOSS");
    assert_eq!(loss.certainty, Certainty::Observed);
    assert!(!broken.verdict.blocking.contains(&loss.id));
    let check = broken
        .checks
        .iter()
        .find(|c| c.check_id == "protection:test_zero")
        .unwrap();
    assert_eq!(check.status, CheckStatus::Inconclusive);
    assert_eq!(check.error_class, Some(ErrorClass::AmbiguousOracle));
}

#[test]
fn two_assertions_naming_the_call_leave_failing_assertion_null() {
    let mut fx = fixture::load(NATIVE, "standard", &FixtureSource::Embedded).unwrap();
    fx.suites
        .iter_mut()
        .find(|s| s.name == "old")
        .unwrap()
        .text
        .push_str("test test_zero_again: retries(0) == 0\n");
    let r = run_fixture(fx, &fake(), "cells = []\n");
    let preserve = finding(stage(&r, "broken"), "BH.BEHAVIOR.PRESERVE");
    assert!(preserve.failing_assertion.is_none());
}

#[test]
fn unavailable_production_probe_leaves_oracle_checks_inconclusive() {
    let rt = Fake {
        failing_probe: Some("corrected"),
        ..fake()
    };
    let r = run_fake(&rt, &expected_text());
    for name in ["code-only", "restored"] {
        let stage = stage(&r, name);
        for id in ["contract:retry-zero", "requirement:retry-nine"] {
            assert_eq!(
                check_status(stage, id),
                CheckStatus::Inconclusive,
                "{name} {id}"
            );
        }
        assert_ne!(stage.verdict.state, State::Pass);
    }
}
