use blindhunk_core::report::{
    CheckResult, CheckStatus, Expectation, MatrixCell, Mismatch, MismatchKind, Observation,
};
use serde::Deserialize;

use crate::fixture::{FixtureError, Source};

#[derive(Deserialize)]
struct ExpectedFile {
    cells: Vec<ExpectedCell>,
}

#[derive(Deserialize)]
struct ExpectedCell {
    cell: String,
    passed: u32,
    total: u32,
    failing: Vec<String>,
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

/// The expected and observed cell sets must be equal. Each expected cell gets one required check:
/// equal results pass; a cancelled or inconclusive observation keeps that status and anything
/// else is a real mismatch. An observed cell with no expectation, or an expected cell that was
/// not observed, fails.
pub fn compare(
    expected: &Source,
    cells: &[MatrixCell],
    observations: &[Observation],
) -> Result<Comparison, FixtureError> {
    let file: ExpectedFile = toml::from_str(&expected.text)
        .map_err(|e| FixtureError(format!("{}: {e}", expected.path)))?;
    let (mut checks, mut mismatches) = (Vec::new(), Vec::new());
    let mut record = |id: &str, want: String, status, got: String, obs: Option<&Observation>| {
        let unknown = matches!(status, CheckStatus::Inconclusive | CheckStatus::Cancelled);
        if status != CheckStatus::Pass {
            mismatches.push(Mismatch {
                kind: MismatchKind::Cell,
                id: id.to_owned(),
                expected: want,
                observed: got,
            });
        }
        checks.push(CheckResult {
            check_id: format!("expect:cell:{id}"),
            required: true,
            status,
            error_class: obs.filter(|_| unknown).and_then(|o| o.error_class),
            scope_rule: None,
            remedy: obs.filter(|_| unknown).and_then(|o| o.remedy.clone()),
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
                    other => (
                        CheckStatus::Inconclusive,
                        format!("{got} ({})", other.as_str()),
                    ),
                }
            }
        };
        record(&want.cell, text, status, got, obs);
    }
    for c in cells {
        if !file.cells.iter().any(|w| w.cell == c.cell_id) {
            let got = counts(c.passed, c.total, &c.failing_test_ids);
            record(
                &c.cell_id,
                "no expectation".into(),
                CheckStatus::Fail,
                got,
                None,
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
