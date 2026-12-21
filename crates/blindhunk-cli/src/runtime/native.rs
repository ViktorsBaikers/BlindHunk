use std::time::Instant;

use blindhunk_core::report::{
    Coverage, CoverageStatus, CoverageUnit, Failure, Observation, RuntimeKind,
};
use serde_json::Value;

use super::{ProbeResult, Runtime, blank, finish, unmeasured};
use crate::fixture::{Fixture, Source};
use crate::native;

const RUNNER: &str = concat!("native-builtin ", env!("CARGO_PKG_VERSION"));

pub struct Native;

fn collection_remedy(e: &native::Error) -> Option<String> {
    matches!(e, native::Error::Syntax(_))
        .then(|| format!("fix the fixture source: {}", e.message()))
}

impl Runtime for Native {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::NativeBuiltin
    }

    fn identity(&self) -> Option<super::RunnerIdentity> {
        Some(super::RunnerIdentity {
            version: RUNNER.to_owned(),
            env: Vec::new(),
        })
    }

    fn run_suite(&self, fixture: &Fixture, production: &Source, suite: &Source) -> Observation {
        let started = Instant::now();
        let mut obs = blank(
            &production.name,
            Some(&suite.name),
            "in-process: native-builtin evaluate {suite} against {production}".into(),
        );
        obs.runner_version = Some(RUNNER.into());
        let error_class = match native::run_suite(&fixture.function, &production.text, &suite.text)
        {
            Ok(run) => {
                obs.tests_collected = run.collected;
                obs.tests_passed = run.passed;
                obs.tests_failed = run.failures.len() as u32;
                for f in run.failures {
                    obs.failing_test_ids.push(f.name.clone());
                    obs.failures.push(Failure {
                        test_id: f.name,
                        assertion: f.assertion,
                        location: format!("{}:{}", fixture.suite_path, f.line),
                        message: f.message,
                    });
                }
                run.error.map(|e| e.class())
            }
            Err(e) => {
                obs.remedy = collection_remedy(&e);
                Some(e.class())
            }
        };
        obs.duration_ms = started.elapsed().as_millis() as u64;
        finish(obs, error_class)
    }

    fn probe(&self, fixture: &Fixture, production: &Source, inputs: &[Vec<Value>]) -> ProbeResult {
        let started = Instant::now();
        let mut obs = blank(
            &production.name,
            None,
            "in-process: native-builtin probe {production}".into(),
        );
        obs.runner_version = Some(RUNNER.into());
        let (outputs, coverage, error_class) =
            match native::probe(&fixture.function, &production.text, inputs) {
                Ok(run) => {
                    obs.tests_collected = inputs.len() as u32;
                    obs.tests_passed = run.outputs.iter().flatten().count() as u32;
                    let coverage = Coverage {
                        production: production.name.clone(),
                        status: CoverageStatus::Measured,
                        numerator: Some(run.executed),
                        denominator: Some(run.body_lines),
                        unit: CoverageUnit::ExecutableBodyLines,
                        reason: None,
                    };
                    (run.outputs, coverage, run.error.map(|e| e.class()))
                }
                Err(e) => {
                    obs.remedy = collection_remedy(&e);
                    let reason = format!("coverage not measured: {}", e.message());
                    (
                        vec![None; inputs.len()],
                        unmeasured(&production.name, &reason),
                        Some(e.class()),
                    )
                }
            };
        obs.duration_ms = started.elapsed().as_millis() as u64;
        ProbeResult {
            observation: finish(obs, error_class),
            outputs,
            coverage,
        }
    }
}
