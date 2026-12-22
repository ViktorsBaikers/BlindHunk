use blindhunk_core::report::{Observation, RuntimeKind};
use serde_json::Value;

#[cfg(unix)]
use super::runner;
use super::{ProbeResult, Runtime};
use crate::fixture::{Fixture, Source};

const KIND: RuntimeKind = RuntimeKind::PythonPytest;

#[derive(Default)]
pub struct Python {
    #[cfg(unix)]
    interpreter: std::sync::OnceLock<Result<imp::Interpreter, runner::Unavailable>>,
    #[cfg(unix)]
    executions: std::sync::Mutex<Option<blindhunk_core::report::Execution>>,
    #[cfg(unix)]
    isolated: Option<blindhunk_runner::plan::RunnerMapping>,
    #[cfg(unix)]
    pinned: Option<(std::path::PathBuf, std::time::Duration)>,
}

#[cfg(unix)]
impl Python {
    /// Runs inside the pinned image with the dependencies of `mapping` (`prepare::mapping`).
    #[doc(hidden)]
    pub fn isolated(mapping: blindhunk_runner::plan::RunnerMapping) -> Self {
        Self {
            isolated: Some(mapping),
            ..Self::default()
        }
    }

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

    fn execution(&self) -> Option<blindhunk_core::report::Execution> {
        #[cfg(unix)]
        {
            self.executions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    fn identity(&self) -> Option<super::RunnerIdentity> {
        #[cfg(unix)]
        {
            imp::identity(self)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    fn run_suite(&self, fixture: &Fixture, production: &Source, suite: &Source) -> Observation {
        #[cfg(unix)]
        {
            imp::run_suite(self, fixture, production, suite)
        }
        #[cfg(not(unix))]
        {
            let _ = fixture;
            super::unsupported(&production.name, Some(&suite.name))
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
            super::unsupported_probe(&production.name, inputs.len())
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::ops::ControlFlow;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::Duration;

    use blindhunk_core::report::{
        Coverage, CoverageStatus, CoverageUnit, ErrorClass, Execution, ExitKind, Failure,
        Observation,
    };
    use blindhunk_runner::plan::RunnerMapping;
    use serde_json::Value;

    use super::Python;
    use crate::fixture::{Fixture, Source};
    use crate::prepare::lacking;
    use crate::runtime::read_probe;
    use crate::runtime::runner::{self, CaseOutcome, Invocation, RunOutcome, Unavailable, invoke};
    use crate::runtime::{
        ProbeResult, blank, cancel_requested, cancelled, failed, finish, probe_failed,
        probe_outputs,
    };

    const TIMEOUT: Duration = Duration::from_secs(60);
    const UV: &str = "uv venv fixtures/retry/python/.venv && uv pip install --python fixtures/retry/python/.venv --require-hashes -r fixtures/retry/python/requirements-dev.txt";
    const PIP: &str = "python3 -m venv fixtures/retry/python/.venv && fixtures/retry/python/.venv/bin/pip install --require-hashes -r fixtures/retry/python/requirements-dev.txt";
    const CELL: &str =
        "{python} -I -B -m pytest -q -pno:cacheprovider --junitxml={work}/junit.xml {tests}";
    const PROBE_ARGS: &str = "probe.py {source_path} {function} inputs.json";

    pub struct Interpreter {
        python: PathBuf,
        version: String,
        /// BLAKE3 of the sorted `name==version` list of every installed distribution.
        packages: String,
        timeout: Duration,
    }

    /// Prints the pytest version, then every installed distribution as `name==version`, sorted.
    const PROBE: &str = "import importlib.metadata as m, pytest; print(pytest.__version__); print(*sorted(f\"{(d.metadata['Name'] or '').lower()}=={d.version}\" for d in m.distributions()), sep=\"\\n\")";

    fn remedy(reason: &str) -> String {
        runner::remedy(
            reason,
            &format!(
                "provision the runner with `{UV}` (without uv: `{PIP}`), or set BLINDHUNK_PYTHON to an interpreter that has pytest installed"
            ),
        )
    }

    fn discover(
        pinned: Option<&(PathBuf, Duration)>,
        isolated: Option<&RunnerMapping>,
        executions: &Mutex<Option<Execution>>,
    ) -> Result<Interpreter, Unavailable> {
        let remedy = |why: &str| match isolated {
            Some(mapping) => format!("{why}; run {}", mapping.remedy),
            None => remedy(why),
        };
        let timeout = pinned.map_or(TIMEOUT, |(_, t)| *t);
        let env = std::env::var_os("BLINDHUNK_PYTHON").filter(|v| !v.is_empty());
        let python = match (isolated, pinned, env) {
            (Some(mapping), ..) => PathBuf::from(&mapping.program),
            (None, Some((path, _)), _) => path.clone(),
            (None, None, Some(path)) => {
                std::path::absolute(&path).unwrap_or_else(|_| PathBuf::from(path))
            }
            (None, None, None) => {
                runner::checkout_root().join("fixtures/retry/python/.venv/bin/python")
            }
        };
        // The isolated interpreter is a container path: the runner checks what holds it.
        if isolated.is_none() && !python.is_file() {
            return Err(Unavailable::runner(remedy(&format!(
                "python interpreter {} does not exist",
                python.display()
            ))));
        }
        let work = runner::work_dir()
            .map_err(|e| Unavailable::runner(format!("cannot create a work directory: {e}")))?;
        let dir = python.parent().unwrap_or(Path::new("/usr/bin"));
        let probe = Invocation {
            argv: vec![
                python.display().to_string(),
                "-I".into(),
                "-c".into(),
                PROBE.into(),
            ],
            env: runner::sanitized_env(dir, work.path()),
            cwd: work.path().to_path_buf(),
            timeout,
        };
        let outcome = invoke(isolated, &probe)
            .map_err(|e| Unavailable::runner(format!("cannot run {}: {e}", python.display())))?;
        runner::note(executions, &outcome);
        if let Some(blocked) = Unavailable::blocked(&outcome, remedy) {
            return Err(blocked);
        }
        if outcome.garbled {
            return Err(Unavailable::garbled(remedy));
        }
        let stdout = runner::hide(&outcome.stdout, outcome.scratch.as_deref());
        let (version, packages) = stdout
            .trim()
            .split_once('\n')
            .unwrap_or((stdout.trim(), ""));
        if outcome.exit.kind == ExitKind::Exited
            && outcome.exit.code == Some(0)
            && !version.is_empty()
        {
            return Ok(Interpreter {
                python,
                version: version.trim().to_owned(),
                packages: blindhunk_repo::identity::file_digest(packages.as_bytes()),
                timeout,
            });
        }
        let detail = outcome.stderr.lines().last().unwrap_or("no output");
        Err(Unavailable::runner(remedy(&format!(
            "pytest is not usable with {} ({detail})",
            python.display()
        ))))
    }

    impl Python {
        /// `Err` carries the full remedy; it is printed once per process, on first discovery.
        fn interpreter(&self) -> Result<&Interpreter, &Unavailable> {
            self.interpreter
                .get_or_init(|| {
                    let (pinned, isolated) = (self.pinned.as_ref(), self.isolated.as_ref());
                    discover(pinned, isolated, &self.executions).inspect_err(|r| {
                        // A refusal is told once, by the `refused:` line.
                        let refused = matches!(
                            r.class,
                            ErrorClass::Refused | ErrorClass::UnsupportedPlatform
                        );
                        if !cancel_requested() && !refused {
                            let why = crate::render::cell(&r.remedy);
                            eprintln!("error: python runner unavailable: {why}");
                        }
                    })
                })
                .as_ref()
        }
    }

    /// The pytest version plus the resolved interpreter path and binary digest.
    pub fn identity(rt: &Python) -> Option<crate::runtime::RunnerIdentity> {
        let interp = rt.interpreter().ok()?;
        let binary = std::fs::read(&interp.python).ok()?;
        Some(crate::runtime::RunnerIdentity {
            version: format!("pytest {}", interp.version),
            env: vec![
                ("python".into(), interp.python.display().to_string()),
                ("python_packages".into(), interp.packages.clone()),
                (
                    "python_digest".into(),
                    blindhunk_repo::identity::file_digest(&binary),
                ),
            ],
        })
    }

    fn asset(name: &str) -> Option<&'static str> {
        crate::runtime::asset("python", name)
    }

    fn execute(
        py: &Python,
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
        // Only pytest itself runs: a plugin on the interpreter's path must not change results.
        let mut env = runner::sanitized_env(dir, work);
        env.push(("PYTEST_DISABLE_PLUGIN_AUTOLOAD".into(), "1".into()));
        let invocation = Invocation {
            argv,
            env,
            cwd: work.to_path_buf(),
            timeout: interp.timeout,
        };
        let mut outcome = invoke(py.isolated.as_ref(), &invocation)
            .map_err(|e| format!("cannot start {}: {e}", interp.python.display()))?;
        runner::note(&py.executions, &outcome);
        outcome.argv[0] = "{python}".into();
        runner::record(&mut outcome, obs);
        Ok(outcome)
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
                if cancel_requested() {
                    return cancelled(&production.name, Some(&suite.name));
                }
                obs.cap = r.cap;
                return failed(obs, r.class, r.remedy.clone());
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
        let work = match runner::stage(&[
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
            // Attached: DEC-006 redacts what follows a lone `-p`.
            "-pno:cacheprovider".into(),
            format!("--junitxml={}", junit.display()),
            tests,
        ];
        let outcome = match execute(py, interp, work.path(), &args, &mut obs) {
            Ok(o) => o,
            Err(e) => return failed(obs, ErrorClass::Internal, e),
        };
        // The first line of every failure that is no assertion, recorded or not.
        let mut thrown = Vec::new();
        let mut class = match outcome.class {
            Some(ErrorClass::Cancelled) => return cancelled(&production.name, Some(&suite.name)),
            Some(class) => Some(class),
            None => classify(&mut obs, &mut thrown, fx, &outcome, &junit, work.path()),
        };
        // A refused result file already says why.
        if obs.remedy.is_none()
            && matches!(
                class,
                Some(ErrorClass::Protocol | ErrorClass::MalformedOutput)
            )
        {
            let paths = [
                (Some(interp.python.as_path()), "{python}"),
                (interp.python.parent(), "{python_dir}"),
            ];
            let mut paths: Vec<_> = paths
                .into_iter()
                .filter_map(|(p, name)| Some((p?.to_path_buf(), name)))
                .collect();
            paths.push((runner::checkout_root(), "{root}"));
            obs.remedy = Some(format!(
                "pytest report is missing, oversized or malformed: {}",
                runner::cause(&outcome, paths)
            ));
        }
        // What was thrown, its type first: the failed tests' messages, else pytest's `E` lines.
        let said: Vec<&str> = match class {
            Some(ErrorClass::NonAssertionFailure) => thrown.iter().map(String::as_str).collect(),
            _ => outcome
                .stdout
                .lines()
                .filter_map(|l| l.strip_prefix("E "))
                .map(str::trim_start)
                .collect(),
        };
        if let Some(remedy) = lacking(py.isolated.as_ref(), class, &said) {
            obs.remedy = Some(remedy);
            class = Some(ErrorClass::Dependency);
        }
        finish(obs, class)
    }

    /// The plain name for a module-level test of the suite file; otherwise qualified by its
    /// class, and by its module too when that is another file.
    fn test_id(module: &str, class: &str, name: &str) -> String {
        match class.strip_prefix(module) {
            Some("") => name.into(),
            Some(inner) if inner.starts_with('.') => format!("{}.{name}", &inner[1..]),
            _ if class.is_empty() => name.into(),
            _ => format!("{class}.{name}"),
        }
    }

    #[cfg(test)]
    #[test]
    fn a_test_of_another_file_keeps_its_module() {
        let id = |class| test_id("tests.test_a", class, "t");
        assert_eq!(
            [id("tests.test_a"), id("tests.test_a.TestB")],
            ["t", "TestB.t"]
        );
        assert_eq!(id("tests.test_ab"), "tests.test_ab.t");
        assert_eq!(id("tests.other.TestB"), "tests.other.TestB.t");
    }

    /// Whether pytest closed its output with a `!` banner: right before the final stats line, or
    /// after it. What a test printed, and the failure messages of the summary, lie further up.
    fn stop_banner(stdout: &str) -> bool {
        let lines: Vec<&str> = stdout.lines().collect();
        let heading =
            |l: &&str| l.starts_with('=') && l.trim_matches('=') == " short test summary info ";
        let lines = &lines[lines.iter().rposition(heading).unwrap_or(0)..];
        let Some(stats) = lines.iter().rposition(|l| is_stats(l)) else {
            return lines.iter().any(|l| l.starts_with('!'));
        };
        let (before, after) = lines.split_at(stats);
        // A banner of several lines ends in the `!` run its first line starts with, or one more.
        let closed = before.last().is_some_and(|last| {
            let text = last.trim_end_matches('!');
            let end = last.len() - text.len();
            text.ends_with(' ')
                && before.iter().any(|l| {
                    let rest = l.trim_start_matches('!');
                    let start = l.len() - rest.len();
                    start > 0 && rest.starts_with(' ') && (start..=start + 1).contains(&end)
                })
        });
        closed || after.iter().any(|l| l.starts_with('!'))
    }

    /// pytest's final stats line, as `1 failed in 0.09s`: between `=` unless quiet.
    fn is_stats(line: &str) -> bool {
        line.trim_matches('=')
            .trim()
            .rsplit_once(" in ")
            .and_then(|(_, time)| time.split_once('s'))
            .is_some_and(|(seconds, rest)| {
                seconds.parse::<f64>().is_ok() && (rest.is_empty() || rest.starts_with(" ("))
            })
    }

    fn classify(
        obs: &mut Observation,
        thrown: &mut Vec<String>,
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
        let cases = match runner::result_text(junit).and_then(|xml| runner::parse_junit(&xml)) {
            Ok(cases) => cases,
            Err(class) => return Some(class),
        };
        let (mut errored, mut foreign, mut nameless) = (false, false, false);
        let rewrite = runner::rewriter(work);
        let module = fx.suite_path.strip_suffix(".py").unwrap_or(&fx.suite_path);
        let module = module.replace('/', ".");
        obs.tests_collected = cases.len() as u32;
        for case in cases {
            nameless |= case.name.is_none();
            match case.outcome {
                CaseOutcome::Passed => obs.tests_passed += 1,
                CaseOutcome::Skipped => {}
                CaseOutcome::Errored { .. } => errored = true,
                CaseOutcome::Failed { message, text } => {
                    let other = non_assertion(&message, &text);
                    foreign |= other;
                    obs.tests_failed += 1;
                    // Cleaned before parsing: `location` skips a path with a space in it.
                    let scratch = outcome.scratch.as_deref();
                    let clean = |s: &str| rewrite(&runner::hide(s, scratch));
                    let name = case.name.as_deref().unwrap_or_default();
                    let class = case.classname.as_deref().unwrap_or_default();
                    let name = clean(&test_id(&module, class, name));
                    let (message, text) = (clean(&message), clean(&text));
                    obs.failing_test_ids.push(name.clone());
                    let first = message.lines().next().unwrap_or_default().to_owned();
                    if other {
                        thrown.push(first.clone());
                    }
                    if obs.failures.len() < runner::MAX_RECORDED_FAILURES {
                        obs.failures.push(Failure {
                            test_id: name,
                            assertion: assertion(&text, &message),
                            location: location(&text, &fx.suite_path),
                            message: first,
                        });
                    }
                }
            }
        }
        runner::note_omitted(obs);
        // An early stop drops the tests pytest had not reached. pytest names it on a `!` banner
        // (`pytest.exit`, `-x`, `--maxfail`, `session.shouldfail`), and `pytest.exit` in a test
        // leaves a nameless case. Output past the cap, or not read to its end, ends the run
        // inconclusive before this, so the banner is never lost unnoticed.
        let stopped = nameless || stop_banner(&outcome.stdout);
        if errored {
            Some(ErrorClass::Collection)
        } else if stopped {
            obs.remedy = Some("pytest stopped before it ran every test (`pytest.exit`, `-x`, `--maxfail`, `session.shouldfail`); remove that and rerun".into());
            Some(ErrorClass::Protocol)
        } else if outcome.exit.code == Some(0) && obs.tests_failed > 0 {
            Some(ErrorClass::Protocol)
        } else if foreign {
            Some(ErrorClass::NonAssertionFailure)
        } else {
            None
        }
    }

    fn broken(
        obs: Observation,
        production: &str,
        inputs: usize,
        class: ErrorClass,
        why: String,
    ) -> ProbeResult {
        let reason = format!("coverage not measured: {why}");
        probe_failed(obs, production, inputs, class, why, &reason)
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
                if cancel_requested() {
                    return crate::runtime::cancelled_probe(&production.name, count);
                }
                let reason = "coverage not measured: python runner unavailable";
                obs.cap = r.cap;
                return probe_failed(
                    obs,
                    &production.name,
                    count,
                    r.class,
                    r.remedy.clone(),
                    reason,
                );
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
        let work = match runner::stage(&[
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
        let outcome = match execute(py, interp, work.path(), &args, &mut obs) {
            Ok(o) => o,
            Err(e) => return broken(obs, &production.name, count, ErrorClass::Internal, e),
        };
        let inputs = (production.name.as_str(), count);
        let isolated = py.isolated.as_ref();
        let (obs, report) = match read_probe(obs, &outcome, work.path(), isolated, inputs, broken) {
            ControlFlow::Continue(read) => read,
            ControlFlow::Break(result) => return result,
        };
        let results = report["outputs"].as_array().map_or(&[][..], Vec::as_slice);
        let (Some(executed), Some(total)) = (report["executed"].as_u64(), report["total"].as_u64())
        else {
            return broken(
                obs,
                &production.name,
                count,
                ErrorClass::Protocol,
                "probe JSON has the wrong shape".into(),
            );
        };
        let coverage = Coverage {
            production: production.name.clone(),
            status: CoverageStatus::Measured,
            numerator: Some(executed as u32),
            denominator: Some(total as u32),
            unit: CoverageUnit::ExecutableBodyLines,
            reason: None,
        };
        probe_outputs(obs, results, coverage)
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
