//! Maps runner records onto report v1. Every match over a runner variant is exhaustive, so a new
//! one cannot slip through as a pass.

use blindhunk_core::report::{self, Backend, ErrorClass, ExitKind, ExitState, TrustTier};
use blindhunk_repo::store::redact::redact_url;
use blindhunk_runner::outcome::{
    self, Cap, CapStatus, Refusal, RefusalCode, RunResult, Termination,
};
use blindhunk_runner::plan::{Context, Plan, Tier};

/// How a finished run ends an observation. `class` is `None` only for a child that exited by
/// itself, whose output decides the verdict.
pub struct Ending {
    pub exit: ExitState,
    pub class: Option<ErrorClass>,
    pub cap: Option<report::Cap>,
    pub remedy: Option<String>,
}

/// How the runner's reason starts when it could not write its journal.
pub(crate) use blindhunk_runner::outcome::JOURNAL_FAILED;

/// Runs a caller-built plan the way the adapters' runs go: cancellable, under the observer in
/// `ctx` (`runtime::context()` supplies the bridge's).
pub fn run_plan(plan: Plan, ctx: &Context) -> RunResult {
    blindhunk_runner::cancel::install();
    blindhunk_runner::execute(&plan, ctx)
}

pub(crate) fn cap_of(cap: Cap) -> (report::Cap, &'static str) {
    match cap {
        Cap::WallTime => (report::Cap::WallTime, "wall_time"),
        Cap::Stdout => (report::Cap::Stdout, "stdout"),
        Cap::Stderr => (report::Cap::Stderr, "stderr"),
        Cap::ScratchBytes => (report::Cap::ScratchBytes, "scratch_bytes"),
        Cap::ScratchFiles => (report::Cap::ScratchFiles, "scratch_files"),
        Cap::FileSize => (report::Cap::FileSize, "file_size"),
        Cap::Memory => (report::Cap::Memory, "memory"),
        Cap::Processes => (report::Cap::Processes, "processes"),
        Cap::CpuTime => (report::Cap::CpuTime, "cpu_time"),
        Cap::CpuRate => (report::Cap::CpuRate, "cpu_rate"),
        Cap::ArtifactCount => (report::Cap::ArtifactCount, "artifact_count"),
        Cap::ArtifactBytes => (report::Cap::ArtifactBytes, "artifact_bytes"),
    }
}

/// `reason`, naming where the journal goes when writing it is what failed.
fn journal_remedy(reason: &str) -> String {
    let dir = super::journal_dir();
    if !reason.starts_with(JOURNAL_FAILED) || dir.as_os_str().is_empty() {
        return reason.to_owned();
    }
    format!(
        "{reason}; make {} a writable directory, or set BLINDHUNK_HOME to one that can hold it",
        dir.display()
    )
}

pub fn ending(result: &RunResult) -> Ending {
    let end = |kind, code, class| Ending {
        exit: ExitState { kind, code },
        class,
        cap: None,
        remedy: None,
    };
    let why = |ending: Ending, remedy: String| Ending {
        remedy: Some(remedy),
        ..ending
    };
    // A run that did not get all its inputs says nothing about the code under test.
    if let (Termination::Exited(_) | Termination::Signaled(_), Some(skipped)) =
        (&result.termination, result.skipped_inputs.first())
    {
        let remedy = format!(
            "input `{}` was not copied: {}",
            skipped.rel.display(),
            skipped.reason
        );
        return why(
            end(ExitKind::InProcess, None, Some(ErrorClass::Internal)),
            remedy,
        );
    }
    match &result.termination {
        Termination::Exited(code) => end(ExitKind::Exited, Some(*code), None),
        Termination::Signaled(signal) => end(
            ExitKind::Signaled,
            Some(*signal),
            Some(ErrorClass::NonAssertionFailure),
        ),
        Termination::Timeout => {
            let limit = result
                .execution
                .caps
                .iter()
                .find(|r| r.cap == Cap::WallTime);
            let limit = limit.map_or_else(String::new, |r| format!(" of {} ms", r.limit));
            let remedy = format!(
                "the run reached its wall_time cap{limit}; fix the test or code that hangs or is too slow, then rerun"
            );
            Ending {
                cap: Some(report::Cap::WallTime),
                ..why(
                    end(ExitKind::Timeout, None, Some(ErrorClass::Timeout)),
                    remedy,
                )
            }
        }
        Termination::CapExceeded(cap) => {
            let limit = result.execution.caps.iter().find(|r| r.cap == *cap);
            let limit = limit.map_or_else(String::new, |r| format!(" of {}", r.limit));
            let (cap, name) = cap_of(*cap);
            let remedy = format!(
                "the run exceeded its {name} cap{limit}; the CLI has no option to raise it, so the code that ran must use less"
            );
            Ending {
                cap: Some(cap),
                ..why(
                    end(ExitKind::Signaled, None, Some(ErrorClass::BudgetExhausted)),
                    remedy,
                )
            }
        }
        Termination::Cancelled => end(ExitKind::Cancelled, None, Some(ErrorClass::Cancelled)),
        Termination::BudgetUnobservable(reason) => why(
            end(
                ExitKind::Signaled,
                None,
                Some(ErrorClass::BudgetUnobservable),
            ),
            reason.clone(),
        ),
        Termination::Refused(refusal) => {
            let class = match refusal.code {
                RefusalCode::UnsupportedPlatform => ErrorClass::UnsupportedPlatform,
                RefusalCode::TierForbidsExecution
                | RefusalCode::RunnerNotApproved
                | RefusalCode::IsolationUnavailable
                | RefusalCode::IsolationRequired => ErrorClass::Refused,
            };
            why(
                end(ExitKind::InProcess, None, Some(class)),
                refusal_of(refusal).remedy,
            )
        }
        Termination::Error(reason) => why(
            end(ExitKind::InProcess, None, Some(ErrorClass::Internal)),
            journal_remedy(reason),
        ),
    }
}

/// The report's refusal. Its text quotes Docker, which may name a URL with a login.
pub(crate) fn refusal_of(refusal: &Refusal) -> report::Refusal {
    report::Refusal {
        code: match refusal.code {
            RefusalCode::TierForbidsExecution => report::RefusalCode::TierForbidsExecution,
            RefusalCode::RunnerNotApproved => report::RefusalCode::RunnerNotApproved,
            RefusalCode::IsolationUnavailable => report::RefusalCode::IsolationUnavailable,
            RefusalCode::IsolationRequired => report::RefusalCode::IsolationRequired,
            RefusalCode::UnsupportedPlatform => report::RefusalCode::UnsupportedPlatform,
        },
        remedy: redact_url(&refusal.remedy),
        diagnostics: refusal.diagnostics.iter().map(|d| redact_url(d)).collect(),
    }
}

pub fn to_execution(execution: &outcome::Execution) -> report::Execution {
    report::Execution {
        tier: match execution.tier {
            Tier::Inspect => TrustTier::Inspect,
            Tier::TrustedLocal => TrustTier::TrustedLocal,
            Tier::Isolated => TrustTier::Isolated,
        },
        backend: match execution.backend {
            outcome::Backend::Local => Backend::Local,
            outcome::Backend::Docker => Backend::Docker,
        },
        image: execution.image.clone(),
        caps: execution
            .caps
            .iter()
            .map(|record| report::CapRecord {
                cap: cap_of(record.cap).0,
                limit: record.limit,
                status: match record.status {
                    CapStatus::Enforced => report::CapStatus::Enforced,
                    CapStatus::Detected => report::CapStatus::Detected,
                    CapStatus::NotEnforced => report::CapStatus::NotEnforced,
                },
            })
            .collect(),
        capability_check: execution.capability_check.as_ref().map(|check| {
            report::CapabilityCheck {
                passed: check.passed,
                checks: check
                    .checks
                    .iter()
                    .map(|row| report::CapabilityRow {
                        name: row.name.clone(),
                        ok: row.ok,
                        detail: redact_url(&row.detail),
                    })
                    .collect(),
            }
        }),
        containment_note: execution.containment_note.clone(),
        refusals: execution.refusals.iter().map(refusal_of).collect(),
        residual_risks: execution
            .residual_risks
            .iter()
            .map(|r| redact_url(r))
            .collect(),
        recovered_runs: super::recovered_runs(),
    }
}

/// Folds one run's record into the adapter's: the first run that measured caps sets them, and
/// each distinct refusal and residual risk is kept once.
pub fn merge(total: &mut Option<report::Execution>, next: report::Execution) {
    let Some(total) = total else {
        *total = Some(next);
        return;
    };
    if total.caps.is_empty() {
        total.caps = next.caps;
    }
    for risk in next.residual_risks {
        if !total.residual_risks.contains(&risk) {
            total.residual_risks.push(risk);
        }
    }
    // A failed check replaces a passed one: no record shows a pass beside `isolation_unavailable`.
    let next_failed = next.capability_check.as_ref().is_some_and(|c| !c.passed);
    if total.capability_check.is_none() || next_failed {
        total.capability_check = next.capability_check;
    }
    for refusal in next.refusals {
        if !total.refusals.contains(&refusal) {
            total.refusals.push(refusal);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[cfg(target_os = "linux")]
    use blindhunk_core::report::State;
    use blindhunk_core::report::{CheckStatus, ErrorClass, ExitKind, Observation, TrustTier};
    use blindhunk_runner::outcome::{Cap, RunObserver, Termination};
    use blindhunk_runner::plan::{Arg, Caps, Input, Plan, PlanKind, RunnerMapping, Tier};
    #[cfg(target_os = "linux")]
    use serde_json::Value;

    use super::*;
    #[cfg(target_os = "linux")]
    use crate::fixture::{self, Fixture, FixtureSource, Source};
    use crate::runtime::{self, blank, finish};
    #[cfg(target_os = "linux")]
    use crate::runtime::{ProbeResult, Runtime};

    /// Copies how `result` ended onto `obs`. An inconclusive or cancelled ending also sets the status;
    /// after a clean exit the caller counts the tests and `finish`es the observation.
    fn to_observation(result: &RunResult, obs: &mut Observation) {
        let ending = ending(result);
        obs.exit_state = ending.exit;
        obs.duration_ms = result.duration.as_millis() as u64;
        obs.cap = ending.cap;
        obs.remedy = ending.remedy;
        obs.error_class = ending.class;
        if obs.error_class.is_some() {
            (obs.status, obs.error_class) = obs.derive_status();
        }
    }

    fn plan(argv: &[&str]) -> Plan {
        Plan {
            kind: PlanKind::Run,
            tier: Tier::TrustedLocal,
            mapping: RunnerMapping {
                id: "sh".into(),
                program: argv[0].into(),
                image: None,
                deps: None,
                remedy: String::new(),
            },
            argv: argv.iter().map(|a| Arg::Lit((*a).into())).collect(),
            cwd: Default::default(),
            inputs: Vec::new(),
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            caps: Caps::default(),
            artifacts: Vec::new(),
            untrusted_candidate: false,
        }
    }

    /// Every cell and probe is refused by a runner that sits on an unsupported platform.
    #[cfg(target_os = "linux")]
    struct Unsupported;

    #[cfg(target_os = "linux")]
    impl Unsupported {
        fn observe(production: &str, suite: Option<&str>) -> blindhunk_core::report::Observation {
            let mut ctx = runtime::context();
            ctx.os = "windows".into();
            let result = run_plan(plan(&["sh"]), &ctx);
            let mut obs = blank(production, suite, "sh".into());
            to_observation(&result, &mut obs);
            obs
        }
    }

    #[cfg(target_os = "linux")]
    impl Runtime for Unsupported {
        fn kind(&self) -> blindhunk_core::report::RuntimeKind {
            blindhunk_core::report::RuntimeKind::PythonPytest
        }

        fn run_suite(
            &self,
            _: &Fixture,
            production: &Source,
            suite: &Source,
        ) -> blindhunk_core::report::Observation {
            Self::observe(&production.name, Some(&suite.name))
        }

        fn probe(&self, _: &Fixture, production: &Source, inputs: &[Vec<Value>]) -> ProbeResult {
            ProbeResult {
                observation: Self::observe(&production.name, None),
                outputs: vec![None; inputs.len()],
                coverage: runtime::unmeasured(&production.name, "refused"),
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unsupported_platform_is_inconclusive_exit_two() {
        let obs = Unsupported::observe("base", Some("old"));
        assert_eq!(obs.status, CheckStatus::Inconclusive);
        assert_eq!(obs.error_class, Some(ErrorClass::UnsupportedPlatform));
        assert!(
            obs.remedy
                .as_deref()
                .unwrap()
                .contains("unsupported on windows")
        );
        let kind = blindhunk_core::report::RuntimeKind::PythonPytest;
        let source = FixtureSource::Embedded;
        let fx = fixture::load(kind, "standard", &source).unwrap();
        let expected = fixture::load_expected(kind, &source).unwrap();
        let opts = crate::demo::Options {
            runtime: kind,
            stages: crate::demo::StageKind::ALL.to_vec(),
            variant: "standard".into(),
        };
        let report = crate::demo::run_with(&Unsupported, &fx, &expected, &opts).unwrap();
        assert_eq!(report.demo_verdict.state, State::Inconclusive);
        assert_eq!(report.process_exit_code, 2);
    }

    /// One termination of every variant, cap and refusal code.
    fn every_termination() -> Vec<Termination> {
        let mut all = vec![Termination::Exited(0)];
        while let Some(next) = all.last().and_then(successor) {
            all.push(next);
        }
        all
    }

    /// The list's order, spelled as an exhaustive match so a new variant must take a place in it.
    fn successor(termination: &Termination) -> Option<Termination> {
        let refused = |code| {
            Termination::Refused(Refusal {
                code,
                remedy: "remedy".into(),
                diagnostics: Vec::new(),
            })
        };
        let capped = Termination::CapExceeded;
        Some(match termination {
            Termination::Exited(_) => Termination::Signaled(9),
            Termination::Signaled(_) => Termination::Timeout,
            Termination::Timeout => capped(Cap::WallTime),
            Termination::CapExceeded(cap) => match cap {
                Cap::WallTime => capped(Cap::Stdout),
                Cap::Stdout => capped(Cap::Stderr),
                Cap::Stderr => capped(Cap::ScratchBytes),
                Cap::ScratchBytes => capped(Cap::ScratchFiles),
                Cap::ScratchFiles => capped(Cap::FileSize),
                Cap::FileSize => capped(Cap::Memory),
                Cap::Memory => capped(Cap::Processes),
                Cap::Processes => capped(Cap::CpuTime),
                Cap::CpuTime => capped(Cap::CpuRate),
                Cap::CpuRate => capped(Cap::ArtifactCount),
                Cap::ArtifactCount => capped(Cap::ArtifactBytes),
                Cap::ArtifactBytes => Termination::Cancelled,
            },
            Termination::Cancelled => Termination::BudgetUnobservable("unreadable".into()),
            Termination::BudgetUnobservable(_) => refused(RefusalCode::TierForbidsExecution),
            Termination::Refused(refusal) => match refusal.code {
                RefusalCode::TierForbidsExecution => refused(RefusalCode::RunnerNotApproved),
                RefusalCode::RunnerNotApproved => refused(RefusalCode::IsolationUnavailable),
                RefusalCode::IsolationUnavailable => refused(RefusalCode::IsolationRequired),
                RefusalCode::IsolationRequired => refused(RefusalCode::UnsupportedPlatform),
                RefusalCode::UnsupportedPlatform => Termination::Error("error".into()),
            },
            Termination::Error(_) => return None,
        })
    }

    #[test]
    fn merged_runs_keep_every_distinct_residual_risk() {
        runtime::temp_home();
        let run = |risks: &[&str]| {
            let mut execution =
                to_execution(&run_plan(plan(&["/bin/true"]), &runtime::context()).execution);
            execution.residual_risks = risks.iter().map(|r| (*r).to_owned()).collect();
            execution
        };
        let mut total = None;
        merge(&mut total, run(&["static", "left behind: a"]));
        merge(&mut total, run(&["static", "left behind: b"]));
        assert_eq!(
            total.unwrap().residual_risks,
            ["static", "left behind: a", "left behind: b"]
        );
    }

    #[test]
    fn a_login_in_a_runner_record_never_reaches_the_report() {
        runtime::temp_home();
        let said =
            |what: &str| format!("{what} https://alice:hunter2-sentinel@registry.invalid/v2/");
        let mut execution = run_plan(plan(&["/bin/true"]), &runtime::context()).execution;
        execution.residual_risks = vec![said("risk")];
        execution.capability_check = Some(outcome::CapabilityCheck {
            passed: false,
            checks: vec![outcome::CapabilityRow {
                name: "image".into(),
                ok: false,
                detail: said("detail"),
            }],
        });
        execution.refusals = vec![Refusal {
            code: RefusalCode::IsolationUnavailable,
            remedy: said("remedy"),
            diagnostics: vec![said("diagnostic")],
        }];
        let told = serde_json::to_string(&to_execution(&execution)).unwrap();
        assert!(!told.contains("hunter2"), "{told}");
        assert_eq!(told.matches("@registry.invalid").count(), 4, "{told}");
    }

    #[test]
    fn a_failed_capability_check_replaces_a_passed_one() {
        runtime::temp_home();
        let run = |passed| {
            let mut execution =
                to_execution(&run_plan(plan(&["/bin/true"]), &runtime::context()).execution);
            execution.capability_check = Some(report::CapabilityCheck {
                passed,
                checks: Vec::new(),
            });
            execution
        };
        let mut total = None;
        for passed in [true, false, true] {
            merge(&mut total, run(passed));
        }
        assert!(!total.unwrap().capability_check.unwrap().passed);
    }

    #[test]
    fn every_termination_maps() {
        let all = every_termination();
        let mut result = run_plan(plan(&["not-run"]), &{
            let mut ctx = runtime::context();
            ctx.os = "windows".into();
            ctx
        });
        use ErrorClass as Class;
        use ExitKind::{Cancelled, Exited, InProcess, Signaled, Timeout};
        let mut expected = vec![
            (Exited, None),
            (Signaled, Some(Class::NonAssertionFailure)),
            (Timeout, Some(Class::Timeout)),
        ];
        expected.extend([(Signaled, Some(Class::BudgetExhausted)); 12]);
        expected.extend([
            (Cancelled, Some(Class::Cancelled)),
            (Signaled, Some(Class::BudgetUnobservable)),
            (InProcess, Some(Class::Refused)),
            (InProcess, Some(Class::Refused)),
            (InProcess, Some(Class::Refused)),
            (InProcess, Some(Class::Refused)),
            (InProcess, Some(Class::UnsupportedPlatform)),
            (InProcess, Some(Class::Internal)),
        ]);
        let mapped: Vec<_> = all
            .iter()
            .map(|t| {
                result.termination = t.clone();
                let ending = ending(&result);
                (ending.exit.kind, ending.class)
            })
            .collect();
        assert_eq!(mapped, expected);
        let codes: Vec<_> = all
            .iter()
            .filter_map(|t| match t {
                Termination::Refused(refusal) => {
                    result.execution.refusals = vec![refusal.clone()];
                    Some(to_execution(&result.execution).refusals[0].code)
                }
                _ => None,
            })
            .collect();
        use blindhunk_core::report::RefusalCode as Code;
        assert_eq!(
            codes,
            [
                Code::TierForbidsExecution,
                Code::RunnerNotApproved,
                Code::IsolationUnavailable,
                Code::IsolationRequired,
                Code::UnsupportedPlatform,
            ]
        );
        for termination in all {
            result.termination = termination.clone();
            let mut obs = blank("base", Some("old"), "t".into());
            to_observation(&result, &mut obs);
            // Counts that would pass, to show only a clean exit may.
            (obs.tests_collected, obs.tests_passed) = (1, 1);
            let obs = finish(obs.clone(), obs.error_class);
            let clean = termination == Termination::Exited(0);
            assert_eq!(obs.status == CheckStatus::Pass, clean, "{termination:?}");
            assert_ne!(obs.status, CheckStatus::Fail, "{termination:?}");
            assert_eq!(
                obs.status == CheckStatus::Cancelled,
                termination == Termination::Cancelled
            );
            if let Termination::CapExceeded(cap) = termination {
                assert_eq!(obs.error_class, Some(ErrorClass::BudgetExhausted));
                assert_eq!(format!("{:?}", obs.cap), format!("Some({cap:?})"));
            }
            if termination == Termination::Timeout {
                assert_eq!(format!("{:?}", obs.cap), "Some(WallTime)");
            }
            // A capped run, the wall time included, says what to do.
            if obs.cap.is_some() {
                let said = obs.remedy.as_deref().is_some_and(|r| !r.is_empty());
                assert!(said, "{termination:?}");
            }
        }
        result.termination = Termination::Exited(0);
        result.skipped_inputs = vec![blindhunk_runner::outcome::Skipped {
            rel: "a".into(),
            reason: "symlink".into(),
        }];
        assert_eq!(ending(&result).class, Some(ErrorClass::Internal));
        let execution = to_execution(&result.execution);
        assert_eq!(execution.tier, TrustTier::TrustedLocal);
        assert_eq!(execution.refusals.len(), 1);
    }

    #[test]
    fn refusals_merge_once_each() {
        use blindhunk_core::report::{Refusal, RefusalCode};
        let mut ctx = runtime::context();
        ctx.os = "windows".into();
        let base = to_execution(&run_plan(plan(&["sh"]), &ctx).execution);
        let with = |codes: &[RefusalCode]| {
            let mut execution = base.clone();
            execution.refusals = codes
                .iter()
                .map(|&code| Refusal {
                    code,
                    remedy: "remedy".into(),
                    diagnostics: Vec::new(),
                })
                .collect();
            execution
        };
        let (first, second) = (
            RefusalCode::UnsupportedPlatform,
            RefusalCode::IsolationRequired,
        );
        let mut total = None;
        merge(&mut total, with(&[first]));
        merge(&mut total, with(&[first, second]));
        assert_eq!(total.unwrap().refusals, with(&[first, second]).refusals);
    }

    #[derive(Default)]
    struct Roots(AtomicUsize);

    impl RunObserver for Roots {
        fn on_root(&self, _: u32, _: u64, _: u32) -> std::io::Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn run_plan_uses_the_bridge_observer_and_remedies() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("in");
        std::fs::write(&source, "custom").unwrap();
        let roots = Arc::new(Roots::default());
        let mut ctx = runtime::context();
        ctx.observer = Some(roots.clone());
        let mut custom = plan(&["sh", "-c", "cp in.txt out.txt"]);
        custom.inputs = vec![Input {
            rel: "in.txt".into(),
            root: dir.path().into(),
            source,
        }];
        custom.artifacts = vec!["out.txt".into()];
        custom.caps.artifact_bytes = 6;
        let result = run_plan(custom.clone(), &ctx);
        assert_eq!(result.termination, Termination::Exited(0));
        assert_eq!(result.artifacts[0].bytes, b"custom");
        assert_eq!(roots.0.load(Ordering::SeqCst), 1);

        custom.caps.artifact_bytes = 5;
        let result = run_plan(custom, &ctx);
        assert_eq!(
            result.termination,
            Termination::CapExceeded(Cap::ArtifactBytes)
        );
        let remedy = ending(&result).remedy.unwrap();
        assert!(
            remedy.contains("artifact_bytes cap of 5") && remedy.ends_with("must use less"),
            "{remedy}"
        );

        // The child is gone before the runner can act on the overflow.
        for (cap, script) in [
            (Cap::Stdout, "echo 12345678"),
            (Cap::Stderr, "echo 12345678 >&2"),
        ] {
            let mut loud = plan(&["sh", "-c", script]);
            (loud.caps.stdout, loud.caps.stderr) = (8, 8);
            let result = run_plan(loud, &ctx);
            assert_eq!(result.termination, Termination::CapExceeded(cap));
            assert_eq!(result.stdout.len().max(result.stderr.len()), 8);
            let limit = result.execution.caps.iter().find(|r| r.cap == cap);
            assert_eq!(limit.map(|r| r.limit), Some(8));
        }

        let mut refused = plan(&["sh"]);
        refused.mapping.program = "other".into();
        let result = run_plan(refused, &ctx);
        let Termination::Refused(refusal) = &result.termination else {
            panic!("{:?}", result.termination)
        };
        let mut obs = blank("base", None, "t".into());
        to_observation(&result, &mut obs);
        assert_eq!(obs.error_class, Some(ErrorClass::Refused));
        assert_eq!(obs.remedy.as_ref(), Some(&refusal.remedy));
        assert_eq!(
            to_execution(&result.execution).refusals[0].remedy,
            refusal.remedy
        );
        assert_eq!(
            roots.0.load(Ordering::SeqCst),
            4,
            "a refusal spawns nothing"
        );

        // Output of exactly the cap is within it.
        for script in ["printf 12345678", "printf 12345678 >&2"] {
            let mut full = plan(&["sh", "-c", script]);
            (full.caps.stdout, full.caps.stderr) = (8, 8);
            let result = run_plan(full, &ctx);
            assert_eq!(result.termination, Termination::Exited(0));
            assert_eq!(result.stdout.len().max(result.stderr.len()), 8);
        }
    }
}
