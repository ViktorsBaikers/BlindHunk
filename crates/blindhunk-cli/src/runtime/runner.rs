//! The cli's only bridge to `blindhunk_runner`: the adapters describe an invocation in their work
//! directory, and it runs as a trusted-local plan over a private copy of that directory.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use blindhunk_core::report::{self, ErrorClass, ExitKind, ExitState, Observation};
use blindhunk_runner::outcome::Termination;
use blindhunk_runner::plan::{Arg, Caps, Input, Plan, PlanKind, RunnerMapping, Tier};
use serde_json::Value;
use tempfile::TempDir;

use super::exec;

/// Largest captured stdout or stderr; a child writing more is killed and reported as over budget.
pub const OUTPUT_CAP: u64 = 1024 * 1024;
/// Largest result file (JUnit, Vitest JSON, package manifest) an adapter reads.
pub const RESULT_CAP: u64 = 16 * 1024 * 1024;
/// The result files the adapters ask their runners to write into the work directory.
const ARTIFACTS: [&str; 2] = ["junit.xml", "vitest.json"];

pub struct Invocation {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    /// The private work directory from `work_dir`; its path is rewritten to `{work}` in results.
    pub cwd: PathBuf,
    pub timeout: Duration,
}

pub struct RunOutcome {
    /// `argv` with the work directory rewritten to `{work}`.
    pub argv: Vec<String>,
    pub exit: ExitState,
    pub stdout: String,
    pub stderr: String,
    pub oversized: bool,
    pub duration_ms: u64,
    /// Set unless the child exited by itself; its output then decides nothing.
    pub class: Option<ErrorClass>,
    pub cap: Option<report::Cap>,
    pub remedy: Option<String>,
    /// The run was refused or ran out of an observable budget.
    pub gated: bool,
    /// What the backend enforced or refused; `None` when cancel kept the run from starting.
    pub execution: Option<report::Execution>,
    /// The run's private root: `stdout` keeps it, anything bound for the report hides it.
    pub scratch: Option<PathBuf>,
}

/// `text` with the run's work directory and private root replaced, so a random path never reaches
/// the report. Apply it to parsed strings: JSON and XML may spell the same path with escapes.
pub fn hide(text: &str, scratch: Option<&Path>) -> String {
    let Some(root) = scratch else {
        return text.to_owned();
    };
    text.replace(&root.join("work").display().to_string(), "{work}")
        .replace(&root.display().to_string(), "{scratch}")
}

fn hide_json(value: &mut Value, scratch: Option<&Path>) {
    match value {
        Value::String(s) => *s = hide(s, scratch),
        Value::Array(items) => items.iter_mut().for_each(|v| hide_json(v, scratch)),
        Value::Object(map) => {
            *map = std::mem::take(map)
                .into_iter()
                .map(|(key, mut v)| {
                    hide_json(&mut v, scratch);
                    (hide(&key, scratch), v)
                })
                .collect();
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

pub fn work_dir() -> io::Result<TempDir> {
    tempfile::Builder::new().prefix("bh-work-").tempdir()
}

/// The repository root this binary was built from; remedies name it as the required cwd.
pub fn checkout_root() -> PathBuf {
    let raw = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    raw.canonicalize().unwrap_or(raw)
}

/// `reason` plus the exact provisioning `action`, anchored at the checkout root.
pub fn remedy(reason: &str, action: &str) -> String {
    format!(
        "{reason}; from the checkout root {}, {action}",
        checkout_root().display()
    )
}

/// A work directory pre-filled with `files` (relative path, text); every path must stay inside it.
pub fn stage(files: &[(&str, &str)]) -> Result<TempDir, String> {
    let io = |e: io::Error| format!("cannot prepare the work directory: {e}");
    if let Some((rel, _)) = files.iter().find(|(rel, _)| {
        !Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    }) {
        return Err(format!(
            "refusing to stage `{rel}` outside the work directory"
        ));
    }
    let work = work_dir().map_err(io)?;
    for (rel, text) in files {
        let path = work.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io)?;
        }
        fs::write(&path, text).map_err(io)?;
    }
    Ok(work)
}

/// Why an adapter cannot run at all; every cell and probe repeats it.
pub struct Unavailable {
    pub class: ErrorClass,
    pub cap: Option<report::Cap>,
    pub remedy: String,
}

impl Unavailable {
    pub fn runner(remedy: String) -> Self {
        Self {
            class: ErrorClass::RunnerUnavailable,
            cap: None,
            remedy,
        }
    }

    /// A version probe that never gave its answer: refused and over-budget runs keep their class,
    /// and a child that could not start is an unavailable runner explained by `provision`.
    pub fn blocked(outcome: &RunOutcome, provision: impl Fn(&str) -> String) -> Option<Self> {
        let remedy = outcome.remedy.as_deref()?;
        match outcome.class? {
            class if outcome.gated => Some(Self {
                class,
                cap: outcome.cap,
                remedy: remedy.to_owned(),
            }),
            ErrorClass::Internal => Some(Self::runner(provision(remedy))),
            _ => None,
        }
    }
}

/// Folds a run's execution record into the adapter's.
pub fn note(total: &Mutex<Option<report::Execution>>, outcome: &RunOutcome) {
    if let Some(next) = &outcome.execution {
        let mut total = total.lock().unwrap_or_else(PoisonError::into_inner);
        exec::merge(&mut total, next.clone());
    }
}

/// The error class a run's ending forces before any output is read.
pub fn forced(outcome: &RunOutcome) -> Option<ErrorClass> {
    outcome.class
}

/// Copies a finished run's argv, exit state, duration and any budget or refusal onto `obs`.
pub fn record(outcome: &RunOutcome, obs: &mut Observation) {
    obs.argv = outcome.argv.clone();
    obs.exit_state = outcome.exit.clone();
    obs.duration_ms = outcome.duration_ms;
    obs.cap = outcome.cap;
    obs.remedy = outcome.remedy.clone();
}

/// The probe's JSON report, or the class and remedy for exit != 0, non-JSON stdout or a `load_error`.
pub fn probe_report(outcome: &RunOutcome, work: &Path) -> Result<Value, (ErrorClass, String)> {
    let report: Option<Value> = (outcome.exit.code == Some(0))
        .then(|| serde_json::from_str(&outcome.stdout).ok())
        .flatten();
    let Some(mut report) = report else {
        return Err((ErrorClass::Protocol, "probe printed no valid JSON".into()));
    };
    hide_json(&mut report, outcome.scratch.as_deref());
    if let Some(why) = report["load_error"].as_str() {
        let remedy = format!("fix the fixture source: {}", rewrite(why, work));
        return Err((ErrorClass::Collection, remedy));
    }
    Ok(report)
}

/// The only environment a child sees; `-I` makes `PYTHON*` variables irrelevant.
pub fn sanitized_env(interpreter_dir: &Path, work: &Path) -> Vec<(String, String)> {
    let work = work.display().to_string();
    [
        (
            "PATH",
            format!("{}:/usr/bin:/bin", interpreter_dir.display()),
        ),
        ("HOME", work.clone()),
        ("TMPDIR", work),
        ("LANG", "C.UTF-8".into()),
        ("TZ", "UTC".into()),
        ("NO_COLOR", "1".into()),
        ("CI", "1".into()),
    ]
    .map(|(k, v)| (k.to_owned(), v))
    .into()
}

/// Replaces the work directory with `{work}` as given and canonical, longest spelling first
/// so a symlinked root cannot leave a half-rewritten path behind.
pub fn rewrite(text: &str, root: &Path) -> String {
    let mut spellings = vec![root.display().to_string()];
    if let Ok(canonical) = root.canonicalize() {
        spellings.push(canonical.display().to_string());
    }
    spellings.sort_by_key(|s| std::cmp::Reverse(s.len()));
    spellings
        .iter()
        .fold(text.to_owned(), |out, s| out.replace(s.as_str(), "{work}"))
}

/// Reads at most `RESULT_CAP` bytes; the flag says the file held more.
pub fn read_capped_bytes(path: &Path) -> io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(RESULT_CAP + 1)
        .read_to_end(&mut bytes)?;
    let over = bytes.len() as u64 > RESULT_CAP;
    bytes.truncate(RESULT_CAP as usize);
    Ok((bytes, over))
}

/// Every regular file below `dir`, keyed by its path relative to `root`.
pub(crate) fn inputs(root: &Path, dir: &Path, out: &mut Vec<Input>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            inputs(root, &entry.path(), out)?;
        } else if kind.is_file() {
            let source = entry.path();
            let rel = source.strip_prefix(root).map_err(io::Error::other)?.into();
            out.push(Input { rel, source });
        }
    }
    Ok(())
}

/// `arg` with a path into the invocation's work directory turned into the run's.
pub(crate) fn map_arg(arg: &str, cwd: &str) -> Arg {
    match arg.split_once(cwd) {
        Some((prefix, rest)) if rest.is_empty() || rest.starts_with('/') => Arg::Work {
            prefix: prefix.into(),
            rel: rest.trim_start_matches('/').into(),
        },
        _ => Arg::Lit(arg.into()),
    }
}

/// The trusted-local plan for `inv`; the approved runner is the interpreter the adapter resolved.
fn plan(inv: &Invocation) -> io::Result<Plan> {
    let Some((program, args)) = inv.argv.split_first() else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty argv"));
    };
    let cwd = inv.cwd.display().to_string();
    let mut argv = vec![Arg::Lit(program.clone())];
    argv.extend(args.iter().map(|a| map_arg(a, &cwd)));
    let mut files = Vec::new();
    inputs(&inv.cwd, &inv.cwd, &mut files)?;
    Ok(Plan {
        kind: PlanKind::Run,
        tier: Tier::TrustedLocal,
        mapping: RunnerMapping {
            id: Path::new(program)
                .file_name()
                .map_or_else(|| program.clone(), |n| n.to_string_lossy().into_owned()),
            program: program.clone(),
            image: None,
            deps: None,
            remedy: String::new(),
        },
        argv,
        cwd: PathBuf::new(),
        inputs: files,
        env: inv.env.clone(),
        caps: Caps {
            wall_time: inv.timeout,
            stdout: OUTPUT_CAP,
            stderr: OUTPUT_CAP,
            ..Caps::default()
        },
        artifacts: ARTIFACTS.iter().map(PathBuf::from).collect(),
        untrusted_candidate: false,
    })
}

pub fn run(inv: &Invocation) -> io::Result<RunOutcome> {
    let argv: Vec<String> = inv.argv.iter().map(|a| rewrite(a, &inv.cwd)).collect();
    if super::cancel_requested() {
        return Ok(RunOutcome {
            argv,
            exit: ExitState {
                kind: ExitKind::Cancelled,
                code: None,
            },
            stdout: String::new(),
            stderr: String::new(),
            oversized: false,
            duration_ms: 0,
            class: Some(ErrorClass::Cancelled),
            cap: None,
            remedy: None,
            gated: false,
            execution: None,
            scratch: None,
        });
    }
    let result = exec::run_plan(plan(inv)?, &super::context());
    let ending = exec::ending(&result);
    let (oversized, gated) = match &result.termination {
        Termination::CapExceeded(cap) => (
            matches!(
                cap,
                blindhunk_runner::outcome::Cap::Stdout | blindhunk_runner::outcome::Cap::Stderr
            ),
            true,
        ),
        Termination::Refused(_) | Termination::BudgetUnobservable(_) => (false, true),
        Termination::Exited(_)
        | Termination::Signaled(_)
        | Termination::Timeout
        | Termination::Cancelled
        | Termination::Error(_) => (false, false),
    };
    // A refused run has no work directory, and rewriting an empty path would mangle every string.
    let work = (!result.work_path.as_os_str().is_empty()).then_some(result.work_path.as_path());
    // `HOME`, `TMPDIR` and `XDG_*` sit beside the work directory, under the scratch root.
    let scratch = work.and_then(Path::parent);
    // Written as collected: the adapters hide run paths in the strings they parse out.
    for artifact in &result.artifacts {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(inv.cwd.join(&artifact.rel))?
            .write_all(&artifact.bytes)?;
    }
    let stdout = String::from_utf8_lossy(&result.stdout);
    Ok(RunOutcome {
        argv,
        exit: ending.exit,
        stdout: work.map_or_else(|| stdout.to_string(), |w| rewrite(&stdout, w)),
        stderr: hide(&String::from_utf8_lossy(&result.stderr), scratch),
        oversized,
        duration_ms: result.duration.as_millis() as u64,
        class: ending.class,
        cap: ending.cap,
        remedy: ending.remedy.map(|r| hide(&r, scratch)),
        gated,
        execution: Some(exec::to_execution(&result.execution)),
        scratch: scratch.map(Path::to_path_buf),
    })
}

pub enum CaseOutcome {
    Passed,
    Failed { message: String, text: String },
    Errored { message: String, text: String },
    Skipped,
}

pub struct Case {
    pub name: String,
    pub outcome: CaseOutcome,
}

/// Every `testcase` in a JUnit XML document; malformed or truncated XML is an error.
pub fn parse_junit(xml: &str) -> Result<Vec<Case>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    if !matches!(
        doc.root_element().tag_name().name(),
        "testsuites" | "testsuite"
    ) {
        return Err(format!(
            "unexpected root element `{}`",
            doc.root_element().tag_name().name()
        ));
    }
    let mut cases = Vec::new();
    for node in doc.descendants().filter(|n| n.has_tag_name("testcase")) {
        let detail = |tag: &str| {
            node.children().find(|c| c.has_tag_name(tag)).map(|c| {
                let message = c.attribute("message").unwrap_or_default().to_owned();
                let text: String = c
                    .children()
                    .filter(|t| t.is_text())
                    .filter_map(|t| t.text())
                    .collect();
                (message, text)
            })
        };
        let outcome = if let Some((message, text)) = detail("failure") {
            CaseOutcome::Failed { message, text }
        } else if let Some((message, text)) = detail("error") {
            CaseOutcome::Errored { message, text }
        } else if node.children().any(|c| c.has_tag_name("skipped")) {
            CaseOutcome::Skipped
        } else {
            CaseOutcome::Passed
        };
        cases.push(Case {
            name: node.attribute("name").unwrap_or_default().to_owned(),
            outcome,
        });
    }
    Ok(cases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junit_cases_and_truncation() {
        let xml = r#"<testsuites><testsuite><testcase name="a"/><testcase name="b"><failure message="m">t</failure></testcase><testcase name="c"><skipped/></testcase></testsuite></testsuites>"#;
        let cases = parse_junit(xml).unwrap();
        assert!(matches!(cases[0].outcome, CaseOutcome::Passed));
        assert!(
            matches!(&cases[1].outcome, CaseOutcome::Failed { message, text } if message == "m" && text == "t")
        );
        assert!(matches!(cases[2].outcome, CaseOutcome::Skipped));
        assert!(parse_junit(&xml[..40]).is_err());
        assert!(parse_junit("<html/>").is_err());
    }

    fn probe_outcome(code: i32, stdout: &str) -> RunOutcome {
        RunOutcome {
            argv: vec![],
            exit: ExitState {
                kind: ExitKind::Exited,
                code: Some(code),
            },
            stdout: stdout.into(),
            stderr: String::new(),
            oversized: false,
            duration_ms: 0,
            class: None,
            cap: None,
            remedy: None,
            gated: false,
            execution: None,
            scratch: None,
        }
    }

    #[test]
    fn probe_report_classifies_load_errors_and_protocol_breaks() {
        let work = tempfile::tempdir().unwrap();
        let load = format!(
            r#"{{"load_error":"X: {}/retries.py"}}"#,
            work.path().display()
        );
        let (class, remedy) = probe_report(&probe_outcome(0, &load), work.path()).unwrap_err();
        assert_eq!(class, ErrorClass::Collection);
        assert_eq!(remedy, "fix the fixture source: X: {work}/retries.py");
        let ok = probe_report(&probe_outcome(0, r#"{"outputs":[]}"#), work.path()).unwrap();
        assert_eq!(ok["outputs"], serde_json::json!([]));
        for outcome in [probe_outcome(1, "{}"), probe_outcome(0, "not json")] {
            let (class, _) = probe_report(&outcome, work.path()).unwrap_err();
            assert_eq!(class, ErrorClass::Protocol);
        }
    }

    #[test]
    fn probe_report_hides_the_run_paths_in_parsed_strings() {
        let mut outcome = probe_outcome(
            0,
            r#"{"outputs":[{"ok":true,"value":["/t/a\u0026b/work/x","/t/a\u0026b/home"]}]}"#,
        );
        outcome.scratch = Some("/t/a&b".into());
        let report = probe_report(&outcome, Path::new("/elsewhere")).unwrap();
        assert_eq!(
            report["outputs"][0]["value"],
            serde_json::json!(["{work}/x", "{scratch}/home"])
        );
    }

    #[test]
    fn rewrite_handles_symlinked_root() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let text = format!("{}/a {}/b", real.display(), link.display());
        assert_eq!(rewrite(&text, &link), "{work}/a {work}/b");
    }

    #[test]
    fn stage_rejects_paths_that_leave_the_work_dir() {
        for rel in ["../x", "/abs", "a/../../x", "./x"] {
            assert!(stage(&[(rel, "t")]).is_err(), "{rel}");
        }
        let work = stage(&[("a/b.txt", "t")]).unwrap();
        assert_eq!(
            fs::read_to_string(work.path().join("a/b.txt")).unwrap(),
            "t"
        );
    }

    #[test]
    fn rewrite_replaces_work_root() {
        let root = Path::new("/tmp/bh-work-x");
        assert_eq!(rewrite("a /tmp/bh-work-x/src b", root), "a {work}/src b");
    }
}
