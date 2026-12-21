use blindhunk_core::report::{Observation, RuntimeKind};
use serde_json::Value;

use super::{ProbeResult, Runtime};
use crate::fixture::{Fixture, Source};

const KIND: RuntimeKind = RuntimeKind::PythonPytest;

#[derive(Default)]
pub struct Python {
    #[cfg(unix)]
    interpreter: std::sync::OnceLock<Result<imp::Interpreter, String>>,
    #[cfg(unix)]
    pinned: Option<(std::path::PathBuf, std::time::Duration)>,
}

#[cfg(unix)]
impl Python {
    /// Uses `python` instead of discovery and `timeout` per invocation instead of 60 s.
    #[doc(hidden)]
    pub fn with_runner(
        python: impl Into<std::path::PathBuf>,
        timeout: std::time::Duration,
    ) -> Self {
        let python = python.into();
        Self {
            pinned: Some((std::path::absolute(&python).unwrap_or(python), timeout)),
            ..Self::default()
        }
    }
}

impl Runtime for Python {
    fn kind(&self) -> RuntimeKind {
        KIND
    }

    fn run_suite(&self, fixture: &Fixture, production: &Source, suite: &Source) -> Observation {
        #[cfg(unix)]
        {
            imp::run_suite(self, fixture, production, suite)
        }
        #[cfg(not(unix))]
        {
            let _ = fixture;
            unsupported(&production.name, Some(&suite.name))
        }
    }

    fn probe(&self, fixture: &Fixture, production: &Source, inputs: &[Vec<Value>]) -> ProbeResult {
        #[cfg(unix)]
        {
            imp::probe(self, fixture, production, inputs)
        }
        #[cfg(not(unix))]
        {
            let _ = fixture;
            ProbeResult {
                observation: unsupported(&production.name, None),
                outputs: vec![None; inputs.len()],
                coverage: super::unmeasured(&production.name, "unsupported platform"),
            }
        }
    }
}

#[cfg(not(unix))]
fn unsupported(production: &str, suite: Option<&str>) -> Observation {
    let mut obs = super::blank(production, suite, "not run: unsupported platform".into());
    obs.remedy = Some("external runtimes need a unix platform in M01".into());
    super::finish(
        obs,
        Some(blindhunk_core::report::ErrorClass::UnsupportedPlatform),
    )
}

#[cfg(unix)]
mod imp {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use blindhunk_core::report::{
        Coverage, CoverageStatus, CoverageUnit, ErrorClass, ExitKind, Failure, Observation,
    };
    use serde_json::Value;

    use super::Python;
    use crate::fixture::{self, Fixture, Source};
    use crate::runtime::runner::{self, CaseOutcome, Invocation, RunOutcome};
    use crate::runtime::{ProbeResult, blank, cancel, cancelled, finish, unmeasured};

    const TIMEOUT: Duration = Duration::from_secs(60);
    const UV: &str = "uv venv fixtures/retry/python/.venv && uv pip install --python fixtures/retry/python/.venv -r fixtures/retry/python/requirements-dev.txt";
    const PIP: &str = "python3 -m venv fixtures/retry/python/.venv && fixtures/retry/python/.venv/bin/pip install -r fixtures/retry/python/requirements-dev.txt";
    const CELL: &str =
        "{python} -I -B -m pytest -q -p no:cacheprovider --junitxml={work}/junit.xml {tests}";
    const PROBE_ARGS: &str = "probe.py {source_path} {function} inputs.json";

    pub struct Interpreter {
        python: PathBuf,
        version: String,
        timeout: Duration,
    }

    fn checkout_root() -> PathBuf {
        let raw = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        raw.canonicalize().unwrap_or(raw)
    }

    fn remedy(reason: &str) -> String {
        format!(
            "{reason}; from the checkout root {root}, provision the runner with `{UV}` (without uv: `{PIP}`), or set BLINDHUNK_PYTHON to an interpreter that has pytest installed",
            root = checkout_root().display()
        )
    }

    fn discover(pinned: Option<&(PathBuf, Duration)>) -> Result<Interpreter, String> {
        let timeout = pinned.map_or(TIMEOUT, |(_, t)| *t);
        let python = match (
            pinned,
            std::env::var_os("BLINDHUNK_PYTHON").filter(|v| !v.is_empty()),
        ) {
            (Some((path, _)), _) => path.clone(),
            (None, Some(path)) => {
                std::path::absolute(&path).unwrap_or_else(|_| PathBuf::from(path))
            }
            (None, None) => checkout_root().join("fixtures/retry/python/.venv/bin/python"),
        };
        if !python.is_file() {
            return Err(remedy(&format!(
                "python interpreter {} does not exist",
                python.display()
            )));
        }
        let work =
            runner::work_dir().map_err(|e| format!("cannot create a work directory: {e}"))?;
        let dir = python.parent().unwrap_or(Path::new("/usr/bin"));
        let outcome = runner::run(&Invocation {
            argv: vec![
                python.display().to_string(),
                "-I".into(),
                "-c".into(),
                "import pytest; print(pytest.__version__)".into(),
            ],
            env: runner::sanitized_env(dir, work.path()),
            cwd: work.path().to_path_buf(),
            timeout,
        })
        .map_err(|e| remedy(&format!("cannot start {}: {e}", python.display())))?;
        let version = outcome.stdout.trim();
        if outcome.exit.kind == ExitKind::Exited
            && outcome.exit.code == Some(0)
            && !version.is_empty()
        {
            return Ok(Interpreter {
                python,
                version: version.to_owned(),
                timeout,
            });
        }
        let detail = outcome.stderr.lines().last().unwrap_or("no output");
        Err(remedy(&format!(
            "pytest is not usable with {} ({detail})",
            python.display()
        )))
    }

    impl Python {
        /// `Err` carries the full remedy; it is printed once per process, on first discovery.
        fn interpreter(&self) -> Result<&Interpreter, &String> {
            self.interpreter
                .get_or_init(|| {
                    discover(self.pinned.as_ref()).inspect_err(|r| {
                        if !cancel::requested() {
                            eprintln!("error: python runner unavailable: {r}");
                        }
                    })
                })
                .as_ref()
        }
    }

    fn asset(name: &str) -> Option<&'static str> {
        let key = format!("python/{name}");
        let (_, bytes) = fixture::embedded().iter().find(|(k, _)| *k == key)?;
        std::str::from_utf8(bytes).ok()
    }

    fn stage(files: &[(&str, &str)]) -> Result<tempfile::TempDir, String> {
        let io = |e: io::Error| format!("cannot prepare the work directory: {e}");
        let work = runner::work_dir().map_err(io)?;
        for (rel, text) in files {
            let path = work.path().join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(io)?;
            }
            fs::write(&path, text).map_err(io)?;
        }
        Ok(work)
    }

    fn failed(mut obs: Observation, class: ErrorClass, remedy: String) -> Observation {
        obs.remedy = Some(remedy);
        finish(obs, Some(class))
    }

    fn execute(
        interp: &Interpreter,
        work: &Path,
        args: &[String],
        obs: &mut Observation,
    ) -> Result<RunOutcome, String> {
        let dir = interp.python.parent().unwrap_or(Path::new("/usr/bin"));
        let mut argv = vec![
            interp.python.display().to_string(),
            "-I".into(),
            "-B".into(),
        ];
        argv.extend_from_slice(args);
        let mut outcome = runner::run(&Invocation {
            argv,
            env: runner::sanitized_env(dir, work),
            cwd: work.to_path_buf(),
            timeout: interp.timeout,
        })
        .map_err(|e| format!("cannot start {}: {e}", interp.python.display()))?;
        outcome.argv[0] = "{python}".into();
        obs.argv = outcome.argv.clone();
        obs.exit_state = outcome.exit.clone();
        obs.duration_ms = outcome.duration_ms;
        Ok(outcome)
    }

    /// The error class a run's exit state forces before any output is read.
    fn forced(outcome: &RunOutcome) -> Option<ErrorClass> {
        if outcome.oversized {
            return Some(ErrorClass::Protocol);
        }
        match outcome.exit.kind {
            ExitKind::Cancelled => Some(ErrorClass::Cancelled),
            ExitKind::Timeout => Some(ErrorClass::Timeout),
            ExitKind::Signaled => Some(ErrorClass::NonAssertionFailure),
            _ => None,
        }
    }

    fn is_ident(s: &str) -> bool {
        s.chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
            && s.chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
    }

    /// The exception type named by a `Type: message` or bare `Type` line.
    fn exception_type(line: &str) -> Option<&str> {
        let head = line.split(':').next()?.trim();
        is_ident(head).then_some(head)
    }

    fn non_assertion(message: &str, text: &str) -> bool {
        let named = exception_type(message).or_else(|| {
            text.lines()
                .find_map(|l| l.strip_prefix('E').filter(|r| r.starts_with(' ')))
                .and_then(|rest| exception_type(rest.trim_start()))
        });
        named.is_some_and(|t| t != "AssertionError" && !t.ends_with(".AssertionError"))
    }

    /// `path.py:line` of the last traceback location in pytest's failure text.
    fn location(text: &str, fallback: &str) -> String {
        text.lines()
            .rev()
            .find_map(|l| {
                let mut parts = l.splitn(3, ':');
                let (path, line) = (parts.next()?, parts.next()?);
                (path.ends_with(".py") && !path.contains(' ') && line.parse::<u32>().is_ok())
                    .then(|| format!("{path}:{line}"))
            })
            .unwrap_or_else(|| fallback.to_owned())
    }

    /// The failing source line (`> ...`) without the `assert` keyword.
    fn assertion(text: &str, message: &str) -> String {
        let line = text
            .lines()
            .find_map(|l| l.strip_prefix('>'))
            .map(str::trim)
            .unwrap_or_else(|| message.lines().next().unwrap_or_default());
        line.strip_prefix("assert ").unwrap_or(line).to_owned()
    }

    pub fn run_suite(
        py: &Python,
        fx: &Fixture,
        production: &Source,
        suite: &Source,
    ) -> Observation {
        let tests = Path::new(&fx.suite_path)
            .parent()
            .map_or_else(|| ".".into(), |p| p.display().to_string());
        let template = CELL.replace("{tests}", &tests);
        let mut obs = blank(&production.name, Some(&suite.name), template);
        let interp = match py.interpreter() {
            Ok(i) => i,
            Err(r) => {
                if cancel::requested() {
                    return cancelled(&production.name, Some(&suite.name));
                }
                return failed(obs, ErrorClass::RunnerUnavailable, r.clone());
            }
        };
        obs.runner_version = Some(format!("pytest {}", interp.version));
        let Some(ini) = asset("pytest.ini") else {
            return failed(
                obs,
                ErrorClass::Internal,
                "embedded pytest.ini is missing".into(),
            );
        };
        let work = match stage(&[
            ("pytest.ini", ini),
            (&fx.source_path, &production.text),
            (&fx.suite_path, &suite.text),
        ]) {
            Ok(w) => w,
            Err(e) => return failed(obs, ErrorClass::Internal, e),
        };
        let junit = work.path().join("junit.xml");
        let args = [
            "-m".into(),
            "pytest".into(),
            "-q".into(),
            "-p".into(),
            "no:cacheprovider".into(),
            format!("--junitxml={}", junit.display()),
            tests,
        ];
        let outcome = match execute(interp, work.path(), &args, &mut obs) {
            Ok(o) => o,
            Err(e) => return failed(obs, ErrorClass::Internal, e),
        };
        let class = match forced(&outcome) {
            Some(ErrorClass::Cancelled) => return cancelled(&production.name, Some(&suite.name)),
            Some(class) => Some(class),
            None => classify(&mut obs, fx, &outcome, &junit, work.path()),
        };
        finish(obs, class)
    }

    fn classify(
        obs: &mut Observation,
        fx: &Fixture,
        outcome: &RunOutcome,
        junit: &Path,
        work: &Path,
    ) -> Option<ErrorClass> {
        match outcome.exit.code {
            Some(5) => return Some(ErrorClass::NoTests),
            Some(2..=4) => return Some(ErrorClass::Collection),
            Some(0 | 1) => {}
            _ => return Some(ErrorClass::Protocol),
        }
        let Ok((bytes, false)) = runner::read_capped_bytes(junit) else {
            return Some(ErrorClass::Protocol);
        };
        let Ok(cases) = String::from_utf8(bytes)
            .map_err(|e| e.to_string())
            .and_then(|xml| runner::parse_junit(&xml))
        else {
            return Some(ErrorClass::Protocol);
        };
        let (mut errored, mut foreign) = (false, false);
        obs.tests_collected = cases.len() as u32;
        for case in cases {
            match case.outcome {
                CaseOutcome::Passed => obs.tests_passed += 1,
                CaseOutcome::Skipped => {}
                CaseOutcome::Errored { .. } => errored = true,
                CaseOutcome::Failed { message, text } => {
                    foreign |= non_assertion(&message, &text);
                    obs.tests_failed += 1;
                    obs.failing_test_ids.push(case.name.clone());
                    let clean = |s: &str| runner::rewrite(s, work);
                    obs.failures.push(Failure {
                        test_id: case.name,
                        assertion: clean(&assertion(&text, &message)),
                        location: clean(&location(&text, &fx.suite_path)),
                        message: clean(message.lines().next().unwrap_or_default()),
                    });
                }
            }
        }
        if errored {
            Some(ErrorClass::Collection)
        } else if foreign {
            Some(ErrorClass::NonAssertionFailure)
        } else {
            None
        }
    }

    fn unavailable_probe(
        mut obs: Observation,
        production: &str,
        inputs: usize,
        remedy: &str,
    ) -> ProbeResult {
        obs.remedy = Some(remedy.to_owned());
        ProbeResult {
            observation: finish(obs, Some(ErrorClass::RunnerUnavailable)),
            outputs: vec![None; inputs],
            coverage: unmeasured(
                production,
                "coverage not measured: python runner unavailable",
            ),
        }
    }

    fn broken(
        obs: Observation,
        production: &str,
        inputs: usize,
        class: ErrorClass,
        why: String,
    ) -> ProbeResult {
        ProbeResult {
            observation: failed(obs, class, why.clone()),
            outputs: vec![None; inputs],
            coverage: unmeasured(production, &format!("coverage not measured: {why}")),
        }
    }

    pub fn probe(
        py: &Python,
        fx: &Fixture,
        production: &Source,
        inputs: &[Vec<Value>],
    ) -> ProbeResult {
        let template = PROBE_ARGS
            .replace("{source_path}", &fx.source_path)
            .replace("{function}", &fx.function);
        let mut obs = blank(
            &production.name,
            None,
            format!("{{python}} -I -B {template}"),
        );
        let count = inputs.len();
        let interp = match py.interpreter() {
            Ok(i) => i,
            Err(r) => {
                if cancel::requested() {
                    return crate::runtime::cancelled_probe(&production.name, count);
                }
                return unavailable_probe(obs, &production.name, count, r);
            }
        };
        let Some(probe_py) = asset("probe.py") else {
            return broken(
                obs,
                &production.name,
                count,
                ErrorClass::Internal,
                "embedded probe.py is missing".into(),
            );
        };
        let inputs_json = Value::from(inputs.to_vec()).to_string();
        let work = match stage(&[
            ("probe.py", probe_py),
            (&fx.source_path, &production.text),
            ("inputs.json", &inputs_json),
        ]) {
            Ok(w) => w,
            Err(e) => return broken(obs, &production.name, count, ErrorClass::Internal, e),
        };
        let args = [
            "probe.py".to_owned(),
            fx.source_path.clone(),
            fx.function.clone(),
            "inputs.json".into(),
        ];
        let outcome = match execute(interp, work.path(), &args, &mut obs) {
            Ok(o) => o,
            Err(e) => return broken(obs, &production.name, count, ErrorClass::Internal, e),
        };
        if let Some(class) = forced(&outcome) {
            if class == ErrorClass::Cancelled {
                return crate::runtime::cancelled_probe(&production.name, count);
            }
            return broken(
                obs,
                &production.name,
                count,
                class,
                format!("probe ended early ({class:?})"),
            );
        }
        let parsed: Option<Value> = (outcome.exit.code == Some(0))
            .then(|| serde_json::from_str(&outcome.stdout).ok())
            .flatten();
        let Some(report) = parsed else {
            return broken(
                obs,
                &production.name,
                count,
                ErrorClass::Protocol,
                "probe printed no valid JSON".into(),
            );
        };
        if let Some(why) = report["load_error"].as_str() {
            let why = runner::rewrite(why, work.path());
            let remedy = format!("fix the fixture source: {why}");
            return broken(obs, &production.name, count, ErrorClass::Collection, remedy);
        }
        let results = report["outputs"].as_array().filter(|o| o.len() == count);
        let (Some(results), Some(executed), Some(total)) = (
            results,
            report["executed"].as_u64(),
            report["total"].as_u64(),
        ) else {
            return broken(
                obs,
                &production.name,
                count,
                ErrorClass::Protocol,
                "probe JSON has the wrong shape".into(),
            );
        };
        let outputs: Vec<Option<Value>> = results
            .iter()
            .map(|r| (r["ok"] == true).then(|| r["value"].clone()))
            .collect();
        obs.tests_collected = count as u32;
        obs.tests_passed = outputs.iter().flatten().count() as u32;
        let class =
            (outputs.iter().any(Option::is_none)).then_some(ErrorClass::NonAssertionFailure);
        ProbeResult {
            observation: finish(obs, class),
            outputs,
            coverage: Coverage {
                production: production.name.clone(),
                status: CoverageStatus::Measured,
                numerator: Some(executed as u32),
                denominator: Some(total as u32),
                unit: CoverageUnit::ExecutableBodyLines,
                reason: None,
            },
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn assertion_versus_foreign_failures() {
            let assertion_text = "def t():\n>       assert retries(0) == 0\nE       assert 3 == 0\n\ntests/test_retries.py:9: AssertionError";
            assert!(!non_assertion("assert 3 == 0", assertion_text));
            assert!(!non_assertion("AssertionError: boom", ""));
            assert!(non_assertion("TypeError: bad", ""));
            assert!(non_assertion("", "x\nE       KeyError: 'a'"));
            assert_eq!(assertion(assertion_text, ""), "retries(0) == 0");
            assert_eq!(location(assertion_text, "f"), "tests/test_retries.py:9");
        }
    }
}
