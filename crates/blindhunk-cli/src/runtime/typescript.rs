use blindhunk_core::report::{Observation, RuntimeKind};
use serde_json::Value;

#[cfg(unix)]
use super::runner;
use super::{ProbeResult, Runtime};
use crate::fixture::{Fixture, Source};

const KIND: RuntimeKind = RuntimeKind::TypescriptVitest;

#[derive(Default)]
pub struct Typescript {
    #[cfg(unix)]
    runner: std::sync::OnceLock<Result<imp::Runner, runner::Unavailable>>,
    #[cfg(unix)]
    executions: std::sync::Mutex<Option<blindhunk_core::report::Execution>>,
    #[cfg(unix)]
    isolated: Option<blindhunk_runner::plan::RunnerMapping>,
    #[cfg(unix)]
    pinned: Option<imp::Pinned>,
}

#[cfg(unix)]
impl Typescript {
    /// Runs inside the pinned image with the dependencies of `mapping` (`prepare::mapping`).
    #[doc(hidden)]
    pub fn isolated(mapping: blindhunk_runner::plan::RunnerMapping) -> Self {
        Self {
            isolated: Some(mapping),
            ..Self::default()
        }
    }

    /// Uses `node` and the `vitest` package directory instead of discovery, and `timeout`
    /// per invocation instead of 60 s.
    #[doc(hidden)]
    pub fn with_runner(
        node: impl Into<std::path::PathBuf>,
        vitest: impl Into<std::path::PathBuf>,
        timeout: std::time::Duration,
    ) -> Self {
        let abs = |p: std::path::PathBuf| std::path::absolute(&p).unwrap_or(p);
        Self {
            pinned: Some((abs(node.into()), abs(vitest.into()), timeout)),
            ..Self::default()
        }
    }
}

impl Runtime for Typescript {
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

    use blindhunk_core::report::{ErrorClass, Execution, ExitKind, Failure, Observation};
    use blindhunk_runner::plan::RunnerMapping;
    use serde::Deserialize;
    use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
    use serde_json::Value;

    use super::Typescript;
    use crate::fixture::{Fixture, Source};
    use crate::prepare::lacking;
    use crate::runtime::read_probe;
    use crate::runtime::runner::{self, Invocation, RunOutcome, Unavailable, invoke};
    use crate::runtime::{
        ProbeResult, blank, cancel_requested, cancelled, failed, finish, probe_failed,
        probe_outputs, unmeasured,
    };

    pub type Pinned = (PathBuf, PathBuf, Duration);

    const TIMEOUT: Duration = Duration::from_secs(60);
    const NPM: &str = "npm ci --prefix fixtures/retry/typescript --ignore-scripts";
    const REASON: &str = "coverage is not measured for the typescript runtime in M01";
    const CELL: &str = "{node} {vitest}/vitest.mjs run --root {work} --globals --reporter=json --outputFile={work}/vitest.json";
    const PROBE_ARGS: &str = "probe.mjs {source_path} {function} inputs.json";
    // Keeps module resolution and Vite's package lookup inside the work directory.
    const PACKAGE_JSON: &str = r#"{"type":"module"}"#;

    pub struct Runner {
        node: PathBuf,
        vitest: PathBuf,
        version: String,
        node_version: String,
        timeout: Duration,
    }

    fn remedy(reason: &str) -> String {
        runner::remedy(
            reason,
            &format!(
                "provision the runner with `{NPM}`, or set BLINDHUNK_NODE/BLINDHUNK_VITEST to a node binary and a vitest package directory"
            ),
        )
    }

    fn env_path(name: &str) -> Option<PathBuf> {
        let value = std::env::var_os(name).filter(|v| !v.is_empty())?;
        Some(std::path::absolute(&value).unwrap_or_else(|_| PathBuf::from(value)))
    }

    /// First absolute PATH entry holding a `node` file; relative entries are never searched.
    fn node_on_path() -> Option<PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("node"))
            .find(|p| p.is_file())
    }

    /// Type stripping is on by default from node 22.18; Vitest 5 supports node 22, 24 and 26+; probes import `.ts` files directly.
    fn strips_types(version: &str) -> bool {
        let mut parts = version
            .trim()
            .trim_start_matches('v')
            .split('.')
            .map(|n| n.parse::<u32>().ok());
        match (parts.next().flatten(), parts.next().flatten()) {
            (Some(major), Some(minor)) => {
                (major == 22 && minor >= 18) || major == 24 || major >= 26
            }
            _ => false,
        }
    }

    fn vitest_version(vitest: &Path) -> Option<String> {
        let (bytes, false) = runner::read_capped_bytes(&vitest.join("package.json")).ok()? else {
            return None;
        };
        let pkg: Value = serde_json::from_slice(&bytes).ok()?;
        pkg["version"].as_str().map(str::to_owned)
    }

    fn discover(
        pinned: Option<&Pinned>,
        isolated: Option<&RunnerMapping>,
        executions: &Mutex<Option<Execution>>,
    ) -> Result<Runner, Unavailable> {
        let remedy = |why: &str| match isolated {
            Some(mapping) => format!("{why}; run {}", mapping.remedy),
            None => remedy(why),
        };
        let timeout = pinned.map_or(TIMEOUT, |p| p.2);
        let node = match (isolated, pinned, env_path("BLINDHUNK_NODE")) {
            (Some(mapping), ..) => PathBuf::from(&mapping.program),
            (None, Some((node, ..)), _) => node.clone(),
            (None, None, Some(node)) => node,
            (None, None, None) => node_on_path()
                .ok_or_else(|| Unavailable::runner(remedy("node was not found on PATH")))?,
        };
        // Isolated paths are container paths: the runner checks what holds them.
        if isolated.is_none() && !node.is_file() {
            return Err(Unavailable::runner(remedy(&format!(
                "node binary {} does not exist",
                node.display()
            ))));
        }
        let vitest = match (isolated, pinned, env_path("BLINDHUNK_VITEST")) {
            (Some(_), ..) => PathBuf::from("/deps/node_modules/vitest"),
            (None, Some((_, vitest, _)), _) => vitest.clone(),
            (None, None, Some(vitest)) => vitest,
            (None, None, None) => {
                runner::checkout_root().join("fixtures/retry/typescript/node_modules/vitest")
            }
        };
        if isolated.is_none() && !vitest.join("vitest.mjs").is_file() {
            return Err(Unavailable::runner(remedy(&format!(
                "vitest package {} has no vitest.mjs",
                vitest.display()
            ))));
        }
        // The host side of the `/deps` mount holds the isolated version.
        let package = isolated
            .and_then(|m| m.deps.as_ref())
            .map_or_else(|| vitest.clone(), |d| d.join("node_modules/vitest"));
        let version = vitest_version(&package);
        let unreadable = || {
            Unavailable::runner(remedy(&format!(
                "vitest package {} has no readable package.json version",
                package.display()
            )))
        };
        // Isolated, the runner's refusal of unprepared dependencies must come first.
        if version.is_none() && isolated.is_none() {
            return Err(unreadable());
        }
        let work = runner::work_dir()
            .map_err(|e| Unavailable::runner(format!("cannot create a work directory: {e}")))?;
        let dir = node.parent().unwrap_or(Path::new("/usr/bin"));
        let probe = Invocation {
            argv: vec![node.display().to_string(), "--version".into()],
            env: runner::sanitized_env(dir, work.path()),
            cwd: work.path().to_path_buf(),
            timeout,
        };
        let outcome = invoke(isolated, &probe)
            .map_err(|e| Unavailable::runner(format!("cannot run {}: {e}", node.display())))?;
        runner::note(executions, &outcome);
        if let Some(blocked) = Unavailable::blocked(&outcome, remedy) {
            return Err(blocked);
        }
        if outcome.garbled {
            return Err(Unavailable::garbled(remedy));
        }
        let node_version = runner::hide(outcome.stdout.trim(), outcome.scratch.as_deref());
        let node_version = node_version.as_str();
        if outcome.exit.kind != ExitKind::Exited || outcome.exit.code != Some(0) {
            let detail = outcome.stderr.lines().last().unwrap_or("no output");
            return Err(Unavailable::runner(remedy(&format!(
                "node is not usable at {} ({detail})",
                node.display()
            ))));
        }
        if !strips_types(node_version) {
            return Err(Unavailable::runner(remedy(&format!(
                "node {node_version} cannot run TypeScript probes (needs node 22.18 or newer 22, 24, or 26 and newer)"
            ))));
        }
        let Some(version) = version else {
            return Err(unreadable());
        };
        Ok(Runner {
            node,
            vitest,
            version,
            node_version: node_version.to_owned(),
            timeout,
        })
    }

    impl Typescript {
        /// `Err` carries the full remedy; it is printed once per process, on first discovery.
        fn runner(&self) -> Result<&Runner, &Unavailable> {
            self.runner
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
                            eprintln!("error: typescript runner unavailable: {why}");
                        }
                    })
                })
                .as_ref()
        }
    }

    /// The dependency lock state next to the resolved vitest package: npm's
    /// `node_modules/.package-lock.json`, else the project `package-lock.json` above it.
    fn lock_state(vitest: &Path) -> Option<Vec<u8>> {
        let modules = vitest.parent()?;
        [
            modules.join(".package-lock.json"),
            modules.parent()?.join("package-lock.json"),
        ]
        .iter()
        .find_map(|p| std::fs::read(p).ok())
    }

    /// The vitest and node versions, the resolved paths, the node binary digest and the lock
    /// state; `None` (never cached) when there is no lock state to pin the installed packages.
    pub fn identity(rt: &Typescript) -> Option<crate::runtime::RunnerIdentity> {
        let run = rt.runner().ok()?;
        let node = std::fs::read(&run.node).ok()?;
        let lock = lock_state(&run.vitest)?;
        let digest = blindhunk_repo::identity::file_digest;
        Some(crate::runtime::RunnerIdentity {
            version: format!("vitest {} node {}", run.version, run.node_version),
            env: vec![
                ("node".into(), run.node.display().to_string()),
                ("node_digest".into(), digest(&node)),
                ("vitest".into(), run.vitest.display().to_string()),
                ("node_modules_lock".into(), digest(&lock)),
            ],
        })
    }

    fn asset(name: &str) -> Option<&'static str> {
        crate::runtime::asset("typescript", name)
    }

    fn execute(
        ts: &Typescript,
        run: &Runner,
        work: &Path,
        args: &[String],
        obs: &mut Observation,
    ) -> Result<RunOutcome, String> {
        let dir = run.node.parent().unwrap_or(Path::new("/usr/bin"));
        let mut argv = vec![run.node.display().to_string()];
        argv.extend_from_slice(args);
        let invocation = Invocation {
            argv,
            env: runner::sanitized_env(dir, work),
            cwd: work.to_path_buf(),
            timeout: run.timeout,
        };
        let mut outcome = invoke(ts.isolated.as_ref(), &invocation)
            .map_err(|e| format!("cannot start {}: {e}", run.node.display()))?;
        runner::note(&ts.executions, &outcome);
        outcome.argv[0] = "{node}".into();
        let vitest = run.vitest.display().to_string();
        for arg in &mut outcome.argv[1..] {
            if let Some(rest) = arg.strip_prefix(&vitest) {
                *arg = format!("{{vitest}}{rest}");
            }
        }
        runner::record(&mut outcome, obs);
        Ok(outcome)
    }

    /// The error name on a failure's first line; only `AssertionError` is a test verdict.
    fn non_assertion(message: &str) -> bool {
        !message
            .split(':')
            .next()
            .is_some_and(|name| name.trim().starts_with("AssertionError"))
    }

    /// The parts of Vitest's JSON report that are read; unknown fields are not kept.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct VitestReport {
        num_total_tests: u64,
        num_passed_tests: Option<u64>,
        num_failed_tests: Option<u64>,
        success: Option<bool>,
        test_results: Vec<VitestFile>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct VitestFile {
        status: String,
        #[serde(default)]
        message: Text,
        assertion_results: Vec<VitestCase>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct VitestCase {
        status: String,
        #[serde(default)]
        full_name: Text,
        #[serde(default)]
        title: Text,
        #[serde(default)]
        failure_messages: First,
    }

    /// A string if it is one. Vitest copies whatever a test threw, so a number or an object is as
    /// real as a string; none of those is kept.
    #[derive(Default)]
    struct Text(Option<String>);

    /// The `Text` at the head of a list.
    #[derive(Default)]
    struct First(Text);

    impl<'de> Deserialize<'de> for Text {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(Loose(false)).map(Text)
        }
    }

    impl<'de> Deserialize<'de> for First {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(Loose(true)).map(|head| First(Text(head)))
        }
    }

    /// Reads a string, or with `true` the string at the head of a list; anything else is `None`.
    struct Loose(bool);

    impl<'de> Visitor<'de> for Loose {
        type Value = Option<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("JSON")
        }

        fn visit_str<E>(self, s: &str) -> Result<Self::Value, E> {
            Ok((!self.0).then(|| s.to_owned()))
        }

        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let head = if self.0 {
                seq.next_element::<Text>()?.and_then(|t| t.0)
            } else {
                None
            };
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(head)
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }

    /// The first line of every error in a report: each file's own message (a load or a hook) and
    /// each failed test's.
    fn thrown(report: &VitestReport) -> Vec<&str> {
        report
            .test_results
            .iter()
            .flat_map(|file| {
                let cases = file.assertion_results.iter();
                std::iter::once(&file.message).chain(cases.map(|case| &case.failure_messages.0))
            })
            .filter_map(|said| said.0.as_deref()?.lines().next())
            .collect()
    }

    /// `path:line` of the first stack frame inside the work directory (already `{work}`-rewritten).
    fn location(stack: &str, fallback: &str) -> String {
        stack
            .lines()
            .find_map(|l| {
                let frame = l.split("{work}/").nth(1)?;
                let frame = frame.split([' ', ')']).next()?;
                let mut parts = frame.splitn(3, ':');
                let (path, line) = (parts.next()?, parts.next()?);
                line.parse::<u32>().ok()?;
                Some(format!("{path}:{line}"))
            })
            .unwrap_or_else(|| fallback.to_owned())
    }

    /// The failing source line of the suite at `location`, else the failure message.
    fn assertion(suite: &Source, suite_path: &str, location: &str, message: &str) -> String {
        let line = location
            .strip_prefix(suite_path)
            .and_then(|r| r.strip_prefix(':'))
            .and_then(|n| n.parse::<usize>().ok())
            .and_then(|n| suite.text.lines().nth(n.checked_sub(1)?));
        line.map_or(message, str::trim)
            .trim_end_matches(';')
            .to_owned()
    }

    pub fn run_suite(
        ts: &Typescript,
        fx: &Fixture,
        production: &Source,
        suite: &Source,
    ) -> Observation {
        let mut obs = blank(&production.name, Some(&suite.name), CELL.into());
        let run = match ts.runner() {
            Ok(r) => r,
            Err(r) => {
                if cancel_requested() {
                    return cancelled(&production.name, Some(&suite.name));
                }
                obs.cap = r.cap;
                return failed(obs, r.class, r.remedy.clone());
            }
        };
        obs.runner_version = Some(format!("vitest {}", run.version));
        let work = match runner::stage(&[
            ("package.json", PACKAGE_JSON),
            (&fx.source_path, &production.text),
            (&fx.suite_path, &suite.text),
        ]) {
            Ok(w) => w,
            Err(e) => return failed(obs, ErrorClass::Internal, e),
        };
        let report = work.path().join("vitest.json");
        let args = [
            run.vitest.join("vitest.mjs").display().to_string(),
            "run".into(),
            "--root".into(),
            work.path().display().to_string(),
            "--globals".into(),
            "--reporter=json".into(),
            format!("--outputFile={}", report.display()),
        ];
        let outcome = match execute(ts, run, work.path(), &args, &mut obs) {
            Ok(o) => o,
            Err(e) => return failed(obs, ErrorClass::Internal, e),
        };
        let mut class = match outcome.class {
            Some(ErrorClass::Cancelled) => return cancelled(&production.name, Some(&suite.name)),
            Some(class) => Some(class),
            None => classify(
                &mut obs,
                fx,
                suite,
                &outcome,
                &report,
                (work.path(), &run.vitest),
            ),
        };
        // A refused result file already says why.
        if obs.remedy.is_none()
            && matches!(
                class,
                Some(ErrorClass::Protocol | ErrorClass::MalformedOutput)
            )
        {
            obs.remedy = Some(protocol_cause(&outcome, run));
        }
        // A file that cannot load, and a hook that threw, say why only in the report.
        if matches!(
            class,
            Some(ErrorClass::Collection | ErrorClass::NonAssertionFailure)
        ) {
            let bytes = runner::read_capped_bytes(&report).map(|(bytes, _)| bytes);
            let doc = serde_json::from_slice::<VitestReport>(&bytes.unwrap_or_default()).ok();
            let said = doc.as_ref().map(thrown).unwrap_or_default();
            if let Some(remedy) = lacking(ts.isolated.as_ref(), class, &said) {
                obs.remedy = Some(remedy);
                class = Some(ErrorClass::Dependency);
            }
        }
        finish(obs, class)
    }

    /// Why a report was unusable: the last stderr line (already `{work}`-rewritten) with machine
    /// paths replaced, cut to 200 chars; else the exit code.
    fn protocol_cause(outcome: &RunOutcome, run: &Runner) -> String {
        let mut paths = vec![
            (run.vitest.clone(), "{vitest}"),
            (runner::checkout_root(), "{root}"),
        ];
        paths.extend(
            run.vitest
                .parent()
                .map(|p| (p.to_path_buf(), "{node_modules}")),
        );
        paths.extend(run.node.parent().map(|p| (p.to_path_buf(), "{node_dir}")));
        format!(
            "vitest report is missing, oversized or malformed: {}",
            runner::cause(outcome, paths)
        )
    }

    fn classify(
        obs: &mut Observation,
        fx: &Fixture,
        suite: &Source,
        outcome: &RunOutcome,
        report: &Path,
        (work, vitest): (&Path, &Path),
    ) -> Option<ErrorClass> {
        if !matches!(outcome.exit.code, Some(0 | 1)) {
            return Some(ErrorClass::Protocol);
        }
        let text = match runner::result_text(report) {
            Ok(text) => text,
            Err(class) => return Some(class),
        };
        if !runner::unique_keys(&text, None) {
            return Some(ErrorClass::MalformedOutput);
        }
        let Ok(doc) = serde_json::from_str::<VitestReport>(&text) else {
            return Some(ErrorClass::Protocol);
        };
        drop(text);
        let vitest = vitest.display().to_string();
        let scratch = outcome.scratch.as_deref();
        let rewrite = runner::rewriter(work);
        let clean = |s: &str| {
            runner::replace_path(&rewrite(&runner::hide(s, scratch)), &vitest, "{vitest}")
        };
        let (mut collection, mut foreign, mut failed_file) = (false, false, false);
        let mut unrun = false;
        for file in &doc.test_results {
            // A file that declares nothing is `no_tests`; one that cannot load is a collection error.
            let message = file.message.0.as_deref().unwrap_or_default();
            let failed = match file.status.as_str() {
                "failed" => true,
                "passed" => false,
                _ => return Some(ErrorClass::Protocol),
            };
            failed_file |= failed;
            collection |= failed
                && file.assertion_results.is_empty()
                && !message.starts_with("No test suite found");
            // A failure outside any test (a hook) is not an assertion verdict either. It may leave
            // no message, so a failed file without a failed case is one too.
            let unexplained = !file.assertion_results.iter().any(|c| c.status == "failed");
            foreign |= failed
                && !file.assertion_results.is_empty()
                && (!message.is_empty() || unexplained);
            for case in &file.assertion_results {
                obs.tests_collected += 1;
                match case.status.as_str() {
                    "passed" => obs.tests_passed += 1,
                    "skipped" | "todo" => {}
                    // Vitest reports a test it never finished, as after `bail`, as pending.
                    "pending" => unrun = true,
                    "failed" => {
                        obs.tests_failed += 1;
                        let name = case.full_name.0.as_deref().or(case.title.0.as_deref());
                        let name = clean(name.unwrap_or_default());
                        let said = case.failure_messages.0.0.as_deref();
                        let stack = clean(said.unwrap_or_default());
                        let first = stack.lines().next().unwrap_or_default();
                        foreign |= non_assertion(first);
                        obs.failing_test_ids.push(name.clone());
                        if obs.failures.len() < runner::MAX_RECORDED_FAILURES {
                            let location = location(&stack, &fx.suite_path);
                            obs.failures.push(Failure {
                                test_id: name,
                                assertion: assertion(suite, &fx.suite_path, &location, first),
                                location,
                                message: first.to_owned(),
                            });
                        }
                    }
                    _ => return Some(ErrorClass::Protocol),
                }
            }
        }
        runner::note_omitted(obs);
        let exit_0 = outcome.exit.code == Some(0);
        // Each summary must agree with the cases, and the exit code with all of them.
        if doc.num_total_tests != u64::from(obs.tests_collected)
            || doc
                .num_passed_tests
                .is_some_and(|n| n != u64::from(obs.tests_passed))
            || doc
                .num_failed_tests
                .is_some_and(|n| n != u64::from(obs.tests_failed))
            // With no results at all, `success: false` contradicts nothing.
            || doc.success.is_some_and(|ok| {
                !doc.test_results.is_empty() && ok == (obs.tests_failed > 0 || failed_file)
            })
            || (exit_0 && (obs.tests_failed > 0 || failed_file))
        {
            Some(ErrorClass::Protocol)
        } else if collection {
            Some(ErrorClass::Collection)
        } else if obs.tests_collected == 0 {
            Some(ErrorClass::NoTests)
        } else if foreign {
            Some(ErrorClass::NonAssertionFailure)
        } else if unrun {
            obs.remedy = Some(
                "vitest stopped before it ran every test (`bail`); remove that and rerun".into(),
            );
            Some(ErrorClass::Protocol)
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
        probe_failed(obs, production, inputs, class, why, REASON)
    }

    pub fn probe(
        ts: &Typescript,
        fx: &Fixture,
        production: &Source,
        inputs: &[Vec<Value>],
    ) -> ProbeResult {
        let template = PROBE_ARGS
            .replace("{source_path}", &fx.source_path)
            .replace("{function}", &fx.function);
        let mut obs = blank(&production.name, None, format!("{{node}} {template}"));
        let count = inputs.len();
        let run = match ts.runner() {
            Ok(r) => r,
            Err(r) => {
                if cancel_requested() {
                    return crate::runtime::cancelled_probe(&production.name, count);
                }
                obs.cap = r.cap;
                return broken(obs, &production.name, count, r.class, r.remedy.clone());
            }
        };
        let Some(probe_mjs) = asset("probe.mjs") else {
            let why = "embedded probe.mjs is missing".into();
            return broken(obs, &production.name, count, ErrorClass::Internal, why);
        };
        let inputs_json = Value::from(inputs.to_vec()).to_string();
        let work = match runner::stage(&[
            ("package.json", PACKAGE_JSON),
            ("probe.mjs", probe_mjs),
            (&fx.source_path, &production.text),
            ("inputs.json", &inputs_json),
        ]) {
            Ok(w) => w,
            Err(e) => return broken(obs, &production.name, count, ErrorClass::Internal, e),
        };
        let args = [
            "probe.mjs".to_owned(),
            fx.source_path.clone(),
            fx.function.clone(),
            "inputs.json".into(),
        ];
        let outcome = match execute(ts, run, work.path(), &args, &mut obs) {
            Ok(o) => o,
            Err(e) => return broken(obs, &production.name, count, ErrorClass::Internal, e),
        };
        let inputs = (production.name.as_str(), count);
        let isolated = ts.isolated.as_ref();
        let (obs, report) = match read_probe(obs, &outcome, work.path(), isolated, inputs, broken) {
            ControlFlow::Continue(read) => read,
            ControlFlow::Break(result) => return result,
        };
        let results = report["outputs"].as_array().map_or(&[][..], Vec::as_slice);
        probe_outputs(obs, results, unmeasured(&production.name, REASON))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn failure_text_helpers() {
            assert!(!non_assertion("AssertionError: expected 3 to be +0"));
            assert!(!non_assertion("AssertionError [ERR_ASSERTION]: x"));
            assert!(non_assertion("TypeError: bad"));
            assert!(non_assertion(""));
            let stack = "AssertionError: x\n    at file://{work}/tests/a.test.ts:8:22\n    at /nm/vitest/run.js:1:2";
            assert_eq!(location(stack, "f"), "tests/a.test.ts:8");
            assert_eq!(location("Error: x", "f"), "f");
            for ok in ["v26.15.1\n", "v26.0.0", "v22.18.0", "v24.0.0"] {
                assert!(strips_types(ok), "{ok}");
            }
            for bad in ["v22.17.9", "v23.6.0", "v25.1.0", "v28", "junk"] {
                assert!(!strips_types(bad), "{bad}");
            }
        }
    }
}
