use std::collections::BTreeSet;

use blindhunk_core::report::{
    Certainty, CheckResult, CheckStatus, ErrorClass, Expectation, MatrixCell, Mismatch,
    MismatchKind, Observation, Stage, State,
};
use serde::Deserialize;

use crate::demo::StageKind;
use crate::fixture::{FixtureError, Source};
use crate::setup::parse::from_toml;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedFile {
    cells: Vec<ExpectedCell>,
    #[serde(default)]
    stages: Vec<ExpectedStage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedCell {
    cell: String,
    passed: u32,
    total: u32,
    failing: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedStage {
    stage: String,
    variant: Option<String>,
    state: State,
    findings: Option<Vec<ExpectedFinding>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedFinding {
    rule: String,
    certainty: Certainty,
    case_id: String,
}

pub struct Comparison {
    pub expectation: Expectation,
    pub checks: Vec<CheckResult>,
}

fn counts(passed: u32, total: u32, failing: &[String]) -> String {
    if failing.is_empty() {
        format!("{passed}/{total}")
    } else {
        format!("{passed}/{total} failing {}", failing.join(","))
    }
}

fn finding_item(rule: &str, certainty: Certainty, case_id: &str) -> String {
    format!(
        "{rule} {} {case_id}",
        format!("{certainty:?}").to_lowercase()
    )
}

fn state_name(state: State) -> String {
    format!("{state:?}").to_uppercase()
}

/// Equal passes. Otherwise a cancelled observed item or dependent evidence is `cancelled`, an
/// inconclusive or stale one `inconclusive`, and anything else a real mismatch.
fn stage_status(equal: bool, observed: Option<State>, evidence: &[&CheckResult]) -> CheckStatus {
    if equal {
        CheckStatus::Pass
    } else if observed == Some(State::Cancelled)
        || evidence.iter().any(|c| c.status == CheckStatus::Cancelled)
    {
        CheckStatus::Cancelled
    } else if observed == Some(State::Inconclusive)
        || evidence.iter().any(|c| c.status != CheckStatus::Pass)
    {
        CheckStatus::Inconclusive
    } else {
        CheckStatus::Fail
    }
}

/// The expected and observed cell sets must be equal. Each expected cell gets one required check:
/// equal results pass; a cancelled, stale or inconclusive observation keeps that status and
/// anything else is a real mismatch. An observed cell with no expectation, or an expected cell that was
/// not observed, fails. Each selected stage gets a check against its expected state, and its
/// finding set when one is declared; a selected stage with no expectation fails. Stage
/// expectations name their variant (default `standard`); only those of `variant` apply and each must name one of `variants`.
pub fn compare(
    expected: &Source,
    variant: &str,
    variants: &[String],
    cells: &[MatrixCell],
    observations: &[Observation],
    stages: &[Stage],
) -> Result<Comparison, FixtureError> {
    let mut file: ExpectedFile = from_toml(&expected.text)
        .map_err(|e| FixtureError::new(format!("{}: {e}", expected.path)))?;
    if let Some(bad) = file
        .stages
        .iter()
        .filter_map(|w| w.variant.as_deref())
        .find(|v| !variants.iter().any(|known| known == v))
    {
        return Err(FixtureError::new(format!(
            "{}: unknown variant `{bad}`",
            expected.path
        )));
    }
    if let Some(bad) = file
        .stages
        .iter()
        .find(|w| !StageKind::ALL.iter().any(|k| k.name() == w.stage))
    {
        return Err(FixtureError::new(format!(
            "{}: unknown stage `{}`",
            expected.path, bad.stage
        )));
    }
    file.stages
        .retain(|w| w.variant.as_deref().unwrap_or("standard") == variant);
    for (i, w) in file.stages.iter().enumerate() {
        if file.stages[..i].iter().any(|p| p.stage == w.stage) {
            return Err(FixtureError::new(format!(
                "{}: duplicate expectation for stage `{}` in variant `{variant}`",
                expected.path, w.stage
            )));
        }
    }
    let (mut checks, mut mismatches) = (Vec::new(), Vec::new());
    let mut record = |kind: MismatchKind,
                      check_id: String,
                      id: &str,
                      want: String,
                      status: CheckStatus,
                      got: String,
                      cause: Option<(Option<ErrorClass>, Option<String>)>| {
        let unknown = matches!(
            status,
            CheckStatus::Inconclusive | CheckStatus::Cancelled | CheckStatus::Stale
        );
        if status != CheckStatus::Pass {
            mismatches.push(Mismatch {
                kind,
                id: id.to_owned(),
                expected: want,
                observed: got,
            });
        }
        let (error_class, remedy) = cause.filter(|_| unknown).unwrap_or_default();
        checks.push(CheckResult {
            check_id,
            required: true,
            status,
            error_class,
            scope_rule: None,
            remedy,
        });
    };
    for want in &file.cells {
        let text = counts(want.passed, want.total, &want.failing);
        let cell = cells.iter().find(|c| c.cell_id == want.cell);
        let obs = cell.and_then(|c| observations.iter().find(|o| o.check_id == c.observation_id));
        let (status, got) = match cell {
            None => (CheckStatus::Fail, "missing".to_owned()),
            Some(c) => {
                let got = counts(c.passed, c.total, &c.failing_test_ids);
                match c.status {
                    CheckStatus::Pass | CheckStatus::Fail if got == text => {
                        (CheckStatus::Pass, got)
                    }
                    CheckStatus::Pass | CheckStatus::Fail => (CheckStatus::Fail, got),
                    CheckStatus::Cancelled => {
                        (CheckStatus::Cancelled, format!("{got} (cancelled)"))
                    }
                    CheckStatus::Stale => (CheckStatus::Stale, format!("{got} (stale)")),
                    other => (
                        CheckStatus::Inconclusive,
                        format!("{got} ({})", other.as_str()),
                    ),
                }
            }
        };
        let cause = obs.map(|o| (o.error_class, o.remedy.clone()));
        record(
            MismatchKind::Cell,
            format!("expect:cell:{}", want.cell),
            &want.cell,
            text,
            status,
            got,
            cause,
        );
    }
    for c in cells {
        if !file.cells.iter().any(|w| w.cell == c.cell_id) {
            let got = counts(c.passed, c.total, &c.failing_test_ids);
            record(
                MismatchKind::Cell,
                format!("expect:cell:{}", c.cell_id),
                &c.cell_id,
                "no expectation".into(),
                CheckStatus::Fail,
                got,
                None,
            );
        }
    }
    for stage in stages {
        if !file.stages.iter().any(|w| w.stage == stage.stage) {
            record(
                MismatchKind::Stage,
                format!("expect:stage:{}", stage.stage),
                &stage.stage,
                "no expectation".into(),
                CheckStatus::Fail,
                state_name(stage.verdict.state),
                None,
            );
        }
    }
    for want in &file.stages {
        let Some(stage) = stages.iter().find(|s| s.stage == want.stage) else {
            continue;
        };
        let evidence: Vec<&CheckResult> = stage
            .checks
            .iter()
            .filter(|c| c.check_id.starts_with("cell:") || c.check_id.starts_with("probe:"))
            .collect();
        let cause = evidence
            .iter()
            .find(|c| c.status != CheckStatus::Pass)
            .map(|c| (c.error_class, c.remedy.clone()));
        let observed = stage.verdict.state;
        record(
            MismatchKind::Stage,
            format!("expect:stage:{}", want.stage),
            &want.stage,
            state_name(want.state),
            stage_status(want.state == observed, Some(observed), &evidence),
            state_name(observed),
            cause.clone(),
        );
        if let Some(findings) = &want.findings {
            let want_set: BTreeSet<String> = findings
                .iter()
                .map(|f| finding_item(&f.rule, f.certainty, &f.case_id))
                .collect();
            let got_set: BTreeSet<String> = stage
                .findings
                .iter()
                .map(|f| {
                    let case = f.witness.as_ref().map_or("", |w| w.case_id.as_str());
                    finding_item(&f.rule, f.certainty, case)
                })
                .collect();
            let join = |s: &BTreeSet<String>| s.iter().cloned().collect::<Vec<_>>().join("; ");
            record(
                MismatchKind::Finding,
                format!("expect:findings:{}", want.stage),
                &want.stage,
                join(&want_set),
                stage_status(want_set == got_set, None, &evidence),
                join(&got_set),
                cause,
            );
        }
    }
    let expectation = Expectation {
        source: expected.path.clone(),
        matched: mismatches.is_empty(),
        mismatches,
    };
    Ok(Comparison {
        expectation,
        checks,
    })
}
