use std::time::{SystemTime, UNIX_EPOCH};

use blindhunk_core::report::{
    CONTAINMENT_NOTE, Matrix, MatrixCell, Report, Run, RuntimeKind, Stage, TrustTier,
};
use blindhunk_core::verdict::{self, EvaluationInput};
use clap::ValueEnum;

use self::analyze::{Changes, Evidence, Probed};
use crate::expect;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::fixture::{self, Fixture, FixtureError, FixtureSource, Source};
use crate::runtime::{self, ProbeResult, Runtime};

pub mod analyze;
pub mod diff;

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

    pub fn production(self) -> &'static str {
        match self {
            Self::Broken => "candidate",
            Self::CodeOnly | Self::Restored => "corrected",
        }
    }

    pub fn suite(self) -> &'static str {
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

pub fn run_in(opts: &Options, source: &FixtureSource) -> Result<Report, FixtureError> {
    let fixture = fixture::load(opts.runtime, &opts.variant, source)?;
    let expected = fixture::load_expected(opts.runtime, source)?;
    run_with(&*runtime::registry(opts.runtime), &fixture, &expected, opts)
}

/// Total rollback units x probe inputs one run may evaluate (each probe is bounded by the step budget).
const MAX_PROBE_WORK: usize = 8_192;
/// Total bytes of reverted-source copies one run may hold.
const MAX_UNIT_BYTES: usize = 64 << 20;

/// Refuses a fixture whose rollback units would exceed the unit, work or memory bounds, counting
/// them from the diff before any unit text is built or any cell is evaluated.
fn check_rollback_work(fixture: &Fixture) -> Result<(), FixtureError> {
    let (mut units, mut bytes) = (0, 0);
    for name in ["candidate", "corrected"] {
        let changed = fixture.production(name);
        let count = diff::unit_count(fixture.production("base"), changed);
        if count > fixture::MAX_ENTRIES {
            return Err(FixtureError::new(format!(
                "more than {} rollback units between base and {name}",
                fixture::MAX_ENTRIES
            )));
        }
        units += count;
        bytes += count * changed.text.len();
    }
    if units * fixture.probe_args.len() > MAX_PROBE_WORK || bytes > MAX_UNIT_BYTES {
        return Err(FixtureError::new(format!(
            "rollback units ({units}) x probe inputs ({}) exceed the {MAX_PROBE_WORK} work or {} MiB copy limit",
            fixture.probe_args.len(),
            MAX_UNIT_BYTES >> 20
        )));
    }
    Ok(())
}

static EXECUTIONS: AtomicUsize = AtomicUsize::new(0);

/// Demo runs started by this process; lets tests prove a replay never executes one.
pub fn executions() -> usize {
    EXECUTIONS.load(Ordering::Relaxed)
}

pub fn run_with(
    rt: &dyn Runtime,
    fixture: &Fixture,
    expected: &Source,
    opts: &Options,
) -> Result<Report, FixtureError> {
    EXECUTIONS.fetch_add(1, Ordering::Relaxed);
    check_rollback_work(fixture)?;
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

    let probe = |production: &Source| -> ProbeResult {
        if runtime::cancel_requested() {
            runtime::cancelled_probe(&production.name, fixture.probe_args.len())
        } else {
            rt.probe(fixture, production, &fixture.probe_args)
        }
    };
    let mut coverage = Vec::new();
    let mut probes = Vec::new();
    for production in &fixture.productions {
        let result = probe(production);
        observations.push(result.observation);
        coverage.push(result.coverage);
        probes.push(Probed {
            name: production.name.clone(),
            outputs: result.outputs,
        });
    }
    let mut changes = Vec::new();
    for name in ["candidate", "corrected"] {
        let units = diff::rollback_units(
            fixture.production("base"),
            fixture.production(name),
            &fixture.source_path,
        );
        for unit in &units {
            let result = probe(&unit.reverted);
            observations.push(result.observation);
            probes.push(Probed {
                name: unit.reverted.name.clone(),
                outputs: result.outputs,
            });
        }
        changes.push(Changes {
            production: name.into(),
            units,
        });
    }

    let selected: Vec<StageKind> = StageKind::ALL
        .into_iter()
        .filter(|s| opts.stages.contains(s))
        .collect();
    let evidence = Evidence {
        fixture,
        cells: &cells,
        observations: &observations,
        probes: &probes,
        changes: &changes,
    };
    let stages: Vec<Stage> = selected
        .iter()
        .map(|s| analyze::stage(*s, &evidence))
        .collect();

    let comparison = expect::compare(
        expected,
        &fixture.variant,
        &fixture.variants,
        &cells,
        &observations,
        &stages,
    )?;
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

/// RFC 3339 UTC from Unix seconds (Hinnant's civil-from-days).
pub(crate) fn rfc3339(secs: u64) -> String {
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
