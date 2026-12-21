#[cfg(unix)]
pub mod cancel;
pub mod native;
pub mod python;
#[cfg(unix)]
pub mod runner;
pub mod typescript;

use blindhunk_core::report::{
    CheckStatus, Coverage, CoverageStatus, CoverageUnit, ErrorClass, ExitKind, ExitState,
    Freshness, Observation, ObservationKind, RuntimeKind,
};
use serde_json::Value;

use crate::fixture::{Fixture, Source};

pub struct ProbeResult {
    pub observation: Observation,
    pub outputs: Vec<Option<Value>>,
    pub coverage: Coverage,
}

pub trait Runtime {
    fn kind(&self) -> RuntimeKind;
    fn run_suite(&self, fixture: &Fixture, production: &Source, suite: &Source) -> Observation;
    fn probe(&self, fixture: &Fixture, production: &Source, inputs: &[Vec<Value>]) -> ProbeResult;
}

pub fn registry(kind: RuntimeKind) -> Box<dyn Runtime> {
    match kind {
        RuntimeKind::NativeBuiltin => Box::new(native::Native),
        RuntimeKind::PythonPytest => Box::new(python::Python::default()),
        RuntimeKind::TypescriptVitest => Box::new(typescript::Typescript),
    }
}

/// Routes SIGINT to the cancel flag; call before any fixture load or spawn.
pub fn cancel_install() {
    #[cfg(unix)]
    cancel::install();
}

pub fn cancel_requested() -> bool {
    #[cfg(unix)]
    {
        cancel::requested()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// An observation with no results yet; `status` follows `error_class` through `derive_status`.
pub fn blank(production: &str, suite: Option<&str>, command_template: String) -> Observation {
    let (check_id, kind) = match suite {
        Some(suite) => (format!("cell:{suite}@{production}"), ObservationKind::Suite),
        None => (format!("probe:{production}"), ObservationKind::Probe),
    };
    Observation {
        check_id,
        kind,
        production: production.to_owned(),
        suite: suite.map(str::to_owned),
        command_template,
        argv: Vec::new(),
        status: CheckStatus::NotRun,
        error_class: None,
        tests_collected: 0,
        tests_passed: 0,
        tests_failed: 0,
        failing_test_ids: Vec::new(),
        failures: Vec::new(),
        duration_ms: 0,
        exit_state: ExitState {
            kind: ExitKind::InProcess,
            code: None,
        },
        freshness: Freshness::Fresh,
        runner_version: None,
        remedy: None,
    }
}

pub fn finish(mut obs: Observation, error_class: Option<ErrorClass>) -> Observation {
    obs.error_class = error_class;
    (obs.status, obs.error_class) = obs.derive_status();
    obs
}

pub fn unmeasured(production: &str, reason: &str) -> Coverage {
    Coverage {
        production: production.to_owned(),
        status: CoverageStatus::Unavailable,
        numerator: None,
        denominator: None,
        unit: CoverageUnit::ExecutableBodyLines,
        reason: Some(reason.to_owned()),
    }
}

pub fn cancelled(production: &str, suite: Option<&str>) -> Observation {
    let mut obs = blank(production, suite, "not run: cancelled".into());
    obs.exit_state.kind = ExitKind::Cancelled;
    finish(obs, Some(ErrorClass::Cancelled))
}

pub fn cancelled_probe(production: &str, inputs: usize) -> ProbeResult {
    ProbeResult {
        observation: cancelled(production, None),
        outputs: vec![None; inputs],
        coverage: unmeasured(production, "cancelled"),
    }
}

/// Observation for an adapter that cannot run: inconclusive with `runner_unavailable`.
pub fn unavailable(
    production: &str,
    suite: Option<&str>,
    kind: RuntimeKind,
    reason: &str,
) -> Observation {
    let mut obs = blank(production, suite, format!("{kind:?}: {reason}"));
    obs.remedy = Some(reason.to_owned());
    finish(obs, Some(ErrorClass::RunnerUnavailable))
}

pub fn unavailable_probe(
    production: &str,
    inputs: usize,
    kind: RuntimeKind,
    reason: &str,
) -> ProbeResult {
    ProbeResult {
        observation: unavailable(production, None, kind, reason),
        outputs: vec![None; inputs],
        coverage: unmeasured(production, reason),
    }
}
