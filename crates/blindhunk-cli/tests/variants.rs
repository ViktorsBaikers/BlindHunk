use std::process::{Command, Output};

use blindhunk_cli::demo::{self, Options, StageKind};
use blindhunk_cli::fixture::{self, FixtureSource};
use blindhunk_cli::runtime;
use blindhunk_core::report::{Category, Certainty, Finding, Report, RuntimeKind, Stage, State};

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");

fn run(variant: &str) -> (Output, Report) {
    let out = Command::new(BIN)
        .args([
            "demo",
            "--runtime",
            "native",
            "--format",
            "json",
            "--variant",
        ])
        .arg(variant)
        .output()
        .expect("spawn blindhunk");
    let report = serde_json::from_slice(&out.stdout).expect("report json");
    (out, report)
}

fn stage<'a>(report: &'a Report, name: &str) -> &'a Stage {
    report.stages.iter().find(|s| s.stage == name).expect(name)
}

fn finding<'a>(stage: &'a Stage, rule: &str) -> &'a Finding {
    stage
        .findings
        .iter()
        .find(|f| f.rule == rule)
        .unwrap_or_else(|| panic!("{rule} in {}", stage.stage))
}

fn states(report: &Report) -> [State; 3] {
    ["broken", "code-only", "restored"].map(|s| stage(report, s).verdict.state)
}

#[test]
fn mixed_block_single_unit_revert_breaks_cap() {
    let (_, report) = run("mixed-block");
    let preserve = finding(stage(&report, "broken"), "BH.BEHAVIOR.PRESERVE");
    let rollback = preserve.rollback.as_ref().expect("rollback");
    assert_eq!(rollback.unit, "src/retries.bhx:2");
    let nine = rollback
        .reverted_outputs
        .iter()
        .find(|o| o.args == [serde_json::json!(9)])
        .expect("reverted output for 9");
    assert_eq!(nine.reverted, serde_json::json!(9));
    assert_eq!(rollback.violated_requirement_ids, ["retry-cap-five"]);
    for f in &stage(&report, "broken").findings {
        assert_eq!(
            f.rollback.as_ref().map(|r| r.unit.as_str()),
            Some("src/retries.bhx:2"),
            "{}",
            f.rule
        );
    }
}

#[test]
fn mixed_block_keeps_both_behavior_findings() {
    let (_, report) = run("mixed-block");
    let broken = stage(&report, "broken");
    let case = |rule| {
        let f = finding(broken, rule);
        (f.certainty, f.witness.as_ref().map(|w| w.case_id.clone()))
    };
    assert_eq!(
        case("BH.BEHAVIOR.PRESERVE"),
        (Certainty::Confirmed, Some("retry-zero".into()))
    );
    assert_eq!(
        case("BH.BEHAVIOR.INTENDED"),
        (Certainty::Confirmed, Some("retry-nine".into()))
    );
}

#[test]
fn mixed_block_stage_verdicts() {
    let (out, report) = run("mixed-block");
    assert_eq!(states(&report), [State::Fail, State::Fail, State::Pass]);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn removed_contract_zero_is_observed_divergence() {
    let (_, report) = run("removed-contract");
    let broken = stage(&report, "broken");
    let preserve = finding(broken, "BH.BEHAVIOR.PRESERVE");
    assert_eq!(preserve.category, Category::ObservedDivergence);
    assert_eq!(preserve.certainty, Certainty::Observed);
    assert!(preserve.message.contains("awaiting intent review"));
    assert_eq!(
        finding(broken, "BH.TESTS.PROTECTION_LOSS").certainty,
        Certainty::Observed
    );
    for s in &report.stages {
        assert!(!s.findings.iter().any(|f| {
            f.certainty == Certainty::Confirmed
                && f.witness
                    .as_ref()
                    .is_some_and(|w| w.args == [serde_json::json!(0)])
        }));
        assert!(s.verdict.blocking.is_empty());
    }
}

#[test]
fn removed_contract_stage_verdicts() {
    let (out, report) = run("removed-contract");
    assert_eq!(
        states(&report),
        [State::Inconclusive, State::Inconclusive, State::Pass]
    );
    let unknown = |name| stage(&report, name).verdict.unknown_checks.clone();
    assert_eq!(
        unknown("broken"),
        ["oracle:input-[0]", "protection:test_zero"]
    );
    assert_eq!(unknown("code-only"), ["protection:test_zero"]);
    assert_eq!(out.status.code(), Some(0));
}

fn run_expected(edit: impl FnOnce(&mut Vec<toml::Value>)) -> Result<Report, fixture::FixtureError> {
    let kind = RuntimeKind::NativeBuiltin;
    let fx = fixture::load(kind, "standard", &FixtureSource::Embedded).unwrap();
    let mut expected = fixture::load_expected(kind, &FixtureSource::Embedded).unwrap();
    let mut doc: toml::Table = expected.text.parse().unwrap();
    edit(doc["stages"].as_array_mut().unwrap());
    expected.text = toml::to_string(&doc).unwrap();
    let opts = Options {
        runtime: kind,
        stages: StageKind::ALL.to_vec(),
        variant: "standard".into(),
    };
    demo::run_with(&*runtime::registry(kind), &fx, &expected, &opts)
}

fn first_with_variant<'a>(stages: &'a mut [toml::Value], variant: &str) -> &'a mut toml::Table {
    stages
        .iter_mut()
        .filter_map(toml::Value::as_table_mut)
        .find(|t| t.get("variant").and_then(toml::Value::as_str) == Some(variant))
        .unwrap()
}

#[test]
fn unknown_expected_variant_is_error() {
    let err = run_expected(|s| {
        first_with_variant(s, "mixed-block").insert("variant".into(), "nope".into());
    })
    .unwrap_err();
    assert!(err.to_string().contains("unknown variant `nope`"), "{err}");
}

#[test]
fn unknown_stage_in_other_variant_is_error() {
    let err = run_expected(|s| {
        first_with_variant(s, "mixed-block").insert("stage".into(), "nope".into());
    })
    .unwrap_err();
    assert!(err.to_string().contains("unknown stage `nope`"), "{err}");
}

#[test]
fn duplicate_stage_expectation_is_error() {
    let err = run_expected(|s| {
        let dup = s[0].clone();
        s.push(dup);
    })
    .unwrap_err();
    assert!(err.to_string().contains("duplicate expectation"), "{err}");
}
