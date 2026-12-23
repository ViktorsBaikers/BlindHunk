#[cfg(unix)]
pub mod exec;
pub mod native;
pub mod python;
#[cfg(unix)]
pub mod runner;
pub mod typescript;

#[cfg(unix)]
use blindhunk_repo::store::redact::redact_url;
#[cfg(unix)]
use blindhunk_runner::journal::{self, Journal};
use std::io::Write;
#[cfg(unix)]
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU32, Ordering};

use blindhunk_core::report::{
    CheckStatus, Coverage, CoverageStatus, CoverageUnit, ErrorClass, Execution, ExitKind,
    ExitState, Freshness, Observation, ObservationKind, RuntimeKind,
};
use serde_json::Value;

use crate::fixture::{Fixture, Source};

pub struct ProbeResult {
    pub observation: Observation,
    pub outputs: Vec<Option<Value>>,
    pub coverage: Coverage,
}

/// What a cached cell result also depends on: the runner's version and the resolved runner
/// (paths and content digests), named so the caller can fingerprint them.
#[derive(Debug, PartialEq, Eq)]
pub struct RunnerIdentity {
    pub version: String,
    pub env: Vec<(String, String)>,
}

pub trait Runtime {
    fn kind(&self) -> RuntimeKind;
    /// `None` when the runner cannot be identified (unavailable): its cells are never cached.
    fn identity(&self) -> Option<RunnerIdentity> {
        None
    }
    /// What the execution backend enforced or refused across this adapter's runs; `None` in
    /// process and before any run.
    fn execution(&self) -> Option<Execution> {
        None
    }
    fn run_suite(&self, fixture: &Fixture, production: &Source, suite: &Source) -> Observation;
    fn probe(&self, fixture: &Fixture, production: &Source, inputs: &[Vec<Value>]) -> ProbeResult;
}

pub fn registry(kind: RuntimeKind) -> Box<dyn Runtime> {
    match kind {
        RuntimeKind::NativeBuiltin => Box::new(native::Native),
        RuntimeKind::PythonPytest => Box::new(python::Python::default()),
        RuntimeKind::TypescriptVitest => Box::new(typescript::Typescript::default()),
    }
}

/// Routes SIGINT and SIGTERM to the cancel flag; call before any fixture load or spawn.
pub fn cancel_install() {
    #[cfg(unix)]
    blindhunk_runner::cancel::install();
}

/// What the bridge runs plans under: the process's defaults with a canonical temp root, so the
/// paths a child prints are the ones rewritten in its output, and the write-ahead journal.
#[cfg(unix)]
pub fn context() -> blindhunk_runner::plan::Context {
    let mut ctx = blindhunk_runner::plan::Context::default();
    if let Ok(root) = ctx.temp_root.canonicalize() {
        ctx.temp_root = root;
    }
    ctx.observer = Some(std::sync::Arc::new(Journal::new(journal_dir())));
    ctx
}

/// `context()` whose journal also names the `bh-work-` directory the run's files are staged in,
/// so recovery removes it too.
#[cfg(unix)]
pub(crate) fn context_staged(staging: &std::path::Path) -> blindhunk_runner::plan::Context {
    let mut ctx = context();
    let journal = Journal::new(journal_dir()).with_staging(staging);
    ctx.observer = Some(std::sync::Arc::new(journal));
    ctx
}

/// `<data>/journal`; empty when there is no store location, and the journal then refuses the run.
#[cfg(unix)]
pub(crate) fn journal_dir() -> std::path::PathBuf {
    blindhunk_repo::store::Location::from_env()
        .map(|l| l.data.join("journal"))
        .unwrap_or_default()
}

/// Gives this test process a private `BLINDHUNK_HOME`, so that a unit test's run never journals into
/// the user's data directory. Call before anything in the test reads it.
#[cfg(all(test, unix))]
pub(crate) fn temp_home() {
    static SET: std::sync::Once = std::sync::Once::new();
    SET.call_once(|| {
        let home = tempfile::Builder::new()
            .prefix("bh-home-")
            .tempdir_in(env!("OUT_DIR"))
            .unwrap()
            .keep();
        // SAFETY: a test that journals calls this first and `Once` holds it until the variable is
        // set; std's other environment reads take the same lock as `set_var`.
        unsafe { std::env::set_var("BLINDHUNK_HOME", home) };
    });
}

static RECOVERED: AtomicU32 = AtomicU32::new(0);

/// Cleans up after earlier processes that died mid-run. Call once, at the start of a command
/// that executes; what could not be cleaned is warned about on `err` and never fails the command.
pub fn recover(err: &mut dyn Write) {
    #[cfg(unix)]
    {
        let report = journal::recover(&journal_dir(), &context());
        RECOVERED.store(report.recovered, Ordering::Relaxed);
        for warning in &report.warnings {
            let _ = writeln!(
                err,
                "warning: recovery: {}",
                crate::render::cell(&redact_url(warning))
            );
        }
    }
    #[cfg(not(unix))]
    let _ = err;
}

/// Runs of earlier processes cleaned up at start.
pub fn recovered_runs() -> u32 {
    RECOVERED.load(Ordering::Relaxed)
}

/// The line that says so, for a command whose report cannot.
pub fn note_recovered(err: &mut dyn Write) {
    let recovered = recovered_runs();
    if recovered > 0 {
        let _ = writeln!(err, "recovered {recovered} interrupted run(s)");
    }
}

pub fn cancel_requested() -> bool {
    #[cfg(unix)]
    {
        blindhunk_runner::cancel::requested()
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
        cap: None,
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

#[cfg(not(unix))]
pub fn unsupported(production: &str, suite: Option<&str>) -> Observation {
    let mut obs = blank(production, suite, "not run: unsupported platform".into());
    obs.remedy = Some("external runtimes need a unix platform in M01".into());
    finish(obs, Some(ErrorClass::UnsupportedPlatform))
}

#[cfg(not(unix))]
pub fn unsupported_probe(production: &str, inputs: usize) -> ProbeResult {
    ProbeResult {
        observation: unsupported(production, None),
        outputs: vec![None; inputs],
        coverage: unmeasured(production, "unsupported platform"),
    }
}

/// The text of an embedded fixture file `<dir>/<name>`, if present and UTF-8.
#[cfg(unix)]
pub fn asset(dir: &str, name: &str) -> Option<&'static str> {
    let key = format!("{dir}/{name}");
    let (_, bytes) = crate::fixture::embedded().iter().find(|(k, _)| *k == key)?;
    std::str::from_utf8(bytes).ok()
}

/// `obs` ended in `class` with `remedy` explaining it.
#[cfg(unix)]
pub fn failed(mut obs: Observation, class: ErrorClass, remedy: String) -> Observation {
    obs.remedy = Some(remedy);
    finish(obs, Some(class))
}

/// A probe that produced no outputs; coverage is unmeasured for `coverage_reason`.
#[cfg(unix)]
pub fn probe_failed(
    obs: Observation,
    production: &str,
    inputs: usize,
    class: ErrorClass,
    remedy: String,
    coverage_reason: &str,
) -> ProbeResult {
    ProbeResult {
        observation: failed(obs, class, remedy),
        outputs: vec![None; inputs],
        coverage: unmeasured(production, coverage_reason),
    }
}

/// A finished probe run's report, its `outputs` counted against the inputs; else the probe result
/// that says why there is none. What an isolated run lacked is a `dependency` problem.
#[cfg(unix)]
pub(crate) fn read_probe(
    obs: Observation,
    outcome: &runner::RunOutcome,
    work: &std::path::Path,
    isolated: Option<&blindhunk_runner::plan::RunnerMapping>,
    (production, inputs): (&str, usize),
    broken: fn(Observation, &str, usize, ErrorClass, String) -> ProbeResult,
) -> ControlFlow<ProbeResult, (Observation, Value)> {
    let broke = |obs, class, why| ControlFlow::Break(broken(obs, production, inputs, class, why));
    if let Some(class) = outcome.class {
        if class == ErrorClass::Cancelled {
            return ControlFlow::Break(cancelled_probe(production, inputs));
        }
        let why = outcome.remedy.clone();
        let why = why.unwrap_or_else(|| format!("probe ended early ({class:?})"));
        return broke(obs, class, why);
    }
    let report = match runner::probe_report(outcome, work) {
        Ok(report) => report,
        Err((class, why)) => {
            let (class, why) = match crate::prepare::lacking(isolated, Some(class), &[&why]) {
                Some(remedy) => (ErrorClass::Dependency, remedy),
                None => (class, why),
            };
            return broke(obs, class, why);
        }
    };
    match runner::probe_results(&report, inputs) {
        Ok(_) => ControlFlow::Continue((obs, report)),
        Err((class, why)) => broke(obs, class, why),
    }
}

/// Probe results from the harness `{ok, value}` entries, one per input.
#[cfg(unix)]
pub fn probe_outputs(mut obs: Observation, results: &[Value], coverage: Coverage) -> ProbeResult {
    let outputs: Vec<Option<Value>> = results
        .iter()
        .map(|r| (r["ok"] == true).then(|| r["value"].clone()))
        .collect();
    obs.tests_collected = results.len() as u32;
    obs.tests_passed = outputs.iter().flatten().count() as u32;
    let class = outputs
        .iter()
        .any(Option::is_none)
        .then_some(ErrorClass::NonAssertionFailure);
    ProbeResult {
        observation: finish(obs, class),
        outputs,
        coverage,
    }
}

#[cfg(all(test, unix))]
mod tests {
    /// The 5 s of REQ-007 hold for the CLI only while it keeps the runner's cleanup time, and a
    /// stalled daemon is given up only while it keeps the runner's limit of one call.
    #[test]
    fn the_cli_keeps_the_default_cleanup_time() {
        let default = blindhunk_runner::plan::Context::default().cancel_cleanup;
        assert_eq!(super::context().cancel_cleanup, default);
        let limit = blindhunk_runner::plan::Context::default().docker.limit;
        assert_eq!(super::context().docker.limit, limit);
    }
}
