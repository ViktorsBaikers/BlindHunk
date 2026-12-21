use std::time::{SystemTime, UNIX_EPOCH};

use blindhunk_core::report::{
    CONTAINMENT_NOTE, CheckResult, CheckStatus, Matrix, MatrixCell, Observation, Report, Run,
    RuntimeKind, Stage, TrustTier,
};
use blindhunk_core::verdict::{self, EvaluationInput};
use clap::ValueEnum;

use crate::expect;
use crate::fixture::{self, Fixture, FixtureError, FixtureSource, Source};
use crate::runtime::{self, Runtime};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StageKind {
    Broken,
    CodeOnly,
    Restored,
}

impl StageKind {
    pub const ALL: [Self; 3] = [Self::Broken, Self::CodeOnly, Self::Restored];

    pub fn name(self) -> &'static str {
        match self {
            Self::Broken => "broken",
            Self::CodeOnly => "code-only",
            Self::Restored => "restored",
        }
    }

    fn production(self) -> &'static str {
        match self {
            Self::Broken => "candidate",
            Self::CodeOnly | Self::Restored => "corrected",
        }
    }

    fn suite(self) -> &'static str {
        match self {
            Self::Broken | Self::CodeOnly => "candidate",
            Self::Restored => "restored",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub runtime: RuntimeKind,
    pub stages: Vec<StageKind>,
    pub variant: String,
}

pub fn run(opts: &Options) -> Result<Report, FixtureError> {
    let fixture = fixture::load(opts.runtime, &opts.variant, &FixtureSource::Embedded)?;
    let expected = fixture::load_expected(opts.runtime, &FixtureSource::Embedded)?;
    run_with(&*runtime::registry(opts.runtime), &fixture, &expected, opts)
}

pub fn run_with(
    rt: &dyn Runtime,
    fixture: &Fixture,
    expected: &Source,
    opts: &Options,
) -> Result<Report, FixtureError> {
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut observations = Vec::new();
    let mut cells = Vec::new();
    for suite in &fixture.suites {
        for production in &fixture.productions {
            let obs = if runtime::cancel_requested() {
                runtime::cancelled(&production.name, Some(&suite.name))
            } else {
                rt.run_suite(fixture, production, suite)
            };
            cells.push(MatrixCell {
                cell_id: format!("{}@{}", suite.name, production.name),
                suite: suite.name.clone(),
                production: production.name.clone(),
                observation_id: obs.check_id.clone(),
                passed: obs.tests_passed,
                total: obs.tests_collected,
                failing_test_ids: obs.failing_test_ids.clone(),
                status: obs.status,
            });
            observations.push(obs);
        }
    }

    let mut coverage = Vec::new();
    for production in &fixture.productions {
        let probe = if runtime::cancel_requested() {
            runtime::cancelled_probe(&production.name, fixture.probe_args.len())
        } else {
            rt.probe(fixture, production, &fixture.probe_args)
        };
        observations.push(probe.observation);
        coverage.push(probe.coverage);
    }

    let selected: Vec<StageKind> = StageKind::ALL
        .into_iter()
        .filter(|s| opts.stages.contains(s))
        .collect();
    let stages: Vec<Stage> = selected
        .iter()
        .map(|s| stage(*s, &cells, &observations))
        .collect();

    let comparison = expect::compare(expected, &cells, &observations)?;
    let demo_verdict = verdict::evaluate(&EvaluationInput {
        scope: "demo".into(),
        checks: comparison.checks,
        findings: Vec::new(),
        errors: Vec::new(),
    });
    Ok(Report {
        schema_version: 1,
        run: Run {
            run_id: format!("run-{:x}-{}", started.as_nanos(), std::process::id()),
            tool_version: env!("CARGO_PKG_VERSION").into(),
            started_at: rfc3339(started.as_secs()),
            runtime: rt.kind(),
            variant: fixture.variant.clone(),
            trust_tier: TrustTier::TrustedLocal,
            containment_note: CONTAINMENT_NOTE.into(),
            selected_checks: selected
                .iter()
                .map(|s| format!("stage:{}", s.name()))
                .collect(),
            seed: 0,
            inputs: fixture.inputs(),
        },
        observations,
        matrix: Matrix { cells },
        stages,
        coverage,
        expectation: comparison.expectation,
        process_exit_code: demo_verdict.exit_code,
        demo_verdict,
        replay: None,
    })
}

/// Cell evidence for one stage; without analysis the stage stays inconclusive.
fn stage(kind: StageKind, cells: &[MatrixCell], observations: &[Observation]) -> Stage {
    let own = format!("{}@{}", kind.suite(), kind.production());
    let mut cell_ids = vec![own.clone()];
    let rest = [
        format!("{}@candidate", kind.suite()),
        format!("{}@base", kind.suite()),
        "old@base".into(),
        "old@candidate".into(),
        "old@corrected".into(),
    ];
    for id in rest {
        if !cell_ids.contains(&id) {
            cell_ids.push(id);
        }
    }
    let check = |check_id: String, cell: &MatrixCell, ran: bool| {
        let unknown = !matches!(cell.status, CheckStatus::Pass | CheckStatus::Fail);
        let obs = observations
            .iter()
            .find(|o| o.check_id == cell.observation_id)
            .filter(|_| unknown);
        CheckResult {
            check_id,
            required: true,
            status: if ran && !unknown {
                CheckStatus::Pass
            } else {
                cell.status
            },
            error_class: obs.and_then(|o| o.error_class),
            scope_rule: None,
            remedy: obs.and_then(|o| o.remedy.clone()),
        }
    };
    let mut checks = Vec::new();
    for id in &cell_ids {
        let cell = cells
            .iter()
            .find(|c| &c.cell_id == id)
            .expect("every stage cell exists");
        if *id == own {
            checks.push(check(format!("suite:{id}"), cell, false));
        }
        checks.push(check(format!("cell:{id}"), cell, true));
    }
    checks.push(CheckResult {
        check_id: format!("analysis:{}", kind.name()),
        required: true,
        status: CheckStatus::NotRun,
        error_class: None,
        scope_rule: None,
        remedy: Some(
            "stage analysis is not available in this build; the stage verdict is provisional"
                .into(),
        ),
    });
    let verdict = verdict::evaluate(&EvaluationInput {
        scope: format!("stage:{}", kind.name()),
        checks: checks.clone(),
        findings: Vec::new(),
        errors: Vec::new(),
    });
    Stage {
        stage: kind.name().into(),
        production: kind.production().into(),
        suite: kind.suite().into(),
        cell_ids,
        checks,
        findings: Vec::new(),
        verdict,
    }
}

/// RFC 3339 UTC from Unix seconds (Hinnant's civil-from-days).
fn rfc3339(secs: u64) -> String {
    let z = (secs / 86_400) as i64 + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let rem = secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}
