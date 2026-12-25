//! The adapters' bridge to `blindhunk_runner`: they describe an invocation in their work
//! directory, and it runs over a private copy of that directory, trusted-local or in the container
//! of an isolated mapping. Preparation builds its own plan (`crate::prepare`).

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use blindhunk_core::report::{self, ErrorClass, ExitKind, ExitState, Failure, Observation};
use blindhunk_repo::store::redact::{redact_argv, redact_url};
use blindhunk_runner::outcome::{RunResult, Termination};
use blindhunk_runner::plan::{Arg, Caps, Input, Plan, PlanKind, RunnerMapping, Tier};
use serde::de::{
    DeserializeSeed, Deserializer, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use serde_json::Value;
use tempfile::TempDir;

use super::exec;

/// Largest captured stdout or stderr; a child writing more is killed and reported as over budget.
pub const OUTPUT_CAP: u64 = 1024 * 1024;
/// Levels a probe value may nest: deeper ones would make a written report unreadable.
const MAX_VALUE_DEPTH: usize = 100;
/// Largest indented form of a probe's JSON report.
const MAX_PROBE_INDENTED: u64 = 4 * OUTPUT_CAP;
/// Largest result file (JUnit, Vitest JSON, package manifest) an adapter reads.
pub const RESULT_CAP: u64 = 16 * 1024 * 1024;
/// Failed tests per run recorded in detail; counts and failing ids always cover all of them.
pub const MAX_RECORDED_FAILURES: usize = 100;
/// Most attributes one JUnit tag may carry; pytest writes at most six.
const MAX_ATTRIBUTES: usize = 64;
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
    /// Stdout was not UTF-8, so `stdout` holds replacement characters.
    pub garbled: bool,
}

impl RunOutcome {
    /// A finished run with `ending`; stderr is rewritten, stdout and the remedy are as they came.
    pub(crate) fn finished(
        result: &RunResult,
        ending: exec::Ending,
        argv: Vec<String>,
        scratch: Option<&Path>,
    ) -> Self {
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
        Self {
            argv,
            exit: ending.exit,
            stdout: String::from_utf8_lossy(&result.stdout).into_owned(),
            stderr: hide(&String::from_utf8_lossy(&result.stderr), scratch),
            oversized,
            duration_ms: result.duration.as_millis() as u64,
            class: ending.class,
            cap: ending.cap,
            remedy: ending.remedy,
            gated,
            execution: Some(exec::to_execution(&result.execution)),
            scratch: scratch.map(Path::to_path_buf),
            garbled: std::str::from_utf8(&result.stdout).is_err(),
        }
    }
}

/// `text` with the run's work directory and private root replaced, so a random path never reaches
/// the report. Apply it to parsed strings: JSON and XML may spell the same path with escapes.
pub fn hide(text: &str, scratch: Option<&Path>) -> String {
    let Some(root) = scratch else {
        return text.to_owned();
    };
    let work = root.join("work").display().to_string();
    let text = replace_path(text, &work, "{work}");
    replace_path(&text, &root.display().to_string(), "{scratch}")
}

/// `text` with `path` replaced by `name`. The isolated root and work directory are short enough
/// to be part of another path (`/scratch-data`), so only whole components match. Every other path
/// is long and unique, and matches anywhere: escaped output glues letters to it (`\n/tmp/...`).
pub fn replace_path(text: &str, path: &str, name: &str) -> String {
    if path.is_empty() {
        return text.to_owned();
    }
    if path != SCRATCH && path != WORK {
        return text.replace(path, name);
    }
    let part = |c: char| c.is_alphanumeric() || "_-~".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (at, found) in text.match_indices(path) {
        let before = text[..at].chars().next_back();
        let mut after = text[at + found.len()..].chars();
        let ends = match after.next() {
            // A full stop ends a sentence unless a name goes on after it.
            Some('.') => !after.next().is_some_and(part),
            next => !next.is_some_and(part),
        };
        if ends && !before.is_some_and(|c| part(c) || c == '.') {
            out.push_str(&text[done..at]);
            out.push_str(name);
            done = at + found.len();
        }
    }
    out.push_str(&text[done..]);
    out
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
    tempfile::Builder::new()
        .prefix("bh-work-")
        // Other local users must not read the staged inputs.
        .permissions(PermissionsExt::from_mode(0o700))
        .tempdir()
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
            remedy: redact_url(&remedy),
        }
    }

    /// A version probe whose answer is not UTF-8.
    pub fn garbled(provision: impl Fn(&str) -> String) -> Self {
        let why = "the version probe printed bytes that are not UTF-8";
        Self {
            class: ErrorClass::MalformedOutput,
            ..Self::runner(provision(why))
        }
    }

    /// A version probe that never gave its answer: refused and over-budget runs keep their class,
    /// and a child that could not start is an unavailable runner explained by `provision`.
    pub fn blocked(outcome: &RunOutcome, provision: impl Fn(&str) -> String) -> Option<Self> {
        if outcome.class == Some(ErrorClass::Timeout) {
            return Some(Self {
                class: ErrorClass::Timeout,
                cap: outcome.cap,
                remedy: "the version probe did not answer within its time limit".into(),
            });
        }
        let remedy = outcome.remedy.as_deref()?;
        match outcome.class? {
            class if outcome.gated => Some(Self {
                class,
                cap: outcome.cap,
                remedy: redact_url(remedy),
            }),
            // Provisioning helps only a program that is not there to start.
            ErrorClass::Internal if remedy.starts_with("cannot start ") => {
                Some(Self::runner(provision(remedy)))
            }
            ErrorClass::Internal => Some(Self::runner(remedy.into())),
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

/// Copies a finished run's argv, exit state, duration and any budget or refusal onto `obs`.
/// What is recorded passes DEC-006 redaction, and `outcome.remedy` is redacted for later users.
pub fn record(outcome: &mut RunOutcome, obs: &mut Observation) {
    outcome.remedy = outcome.remedy.as_deref().map(redact_url);
    obs.argv = redact_argv(&outcome.argv);
    obs.exit_state = outcome.exit.clone();
    obs.duration_ms = outcome.duration_ms;
    obs.cap = outcome.cap;
    obs.remedy = outcome.remedy.clone();
}

/// The probe's JSON report, or the class and remedy for exit != 0, non-JSON stdout or a `load_error`.
pub fn probe_report(outcome: &RunOutcome, work: &Path) -> Result<Value, (ErrorClass, String)> {
    let refused = |why: String| Err((ErrorClass::MalformedOutput, why));
    if outcome.exit.code == Some(0) {
        if outcome.garbled {
            return refused("probe printed bytes that are not UTF-8".into());
        }
        // The report object, its `outputs` array and one entry lie around a value.
        if depth(&outcome.stdout) > MAX_VALUE_DEPTH + 3 {
            return refused(format!(
                "a probe value is nested deeper than {MAX_VALUE_DEPTH} levels"
            ));
        }
    }
    let report: Option<Value> = (outcome.exit.code == Some(0))
        .then(|| serde_json::from_str(&outcome.stdout).ok())
        .flatten();
    let Some(mut report) = report else {
        return Err((ErrorClass::Protocol, "probe printed no valid JSON".into()));
    };
    // What a fixture function returned sits under `value`, and may repeat keys.
    if !unique_keys(&outcome.stdout, Some("value")) {
        let why = "probe JSON repeats a key".into();
        return Err((ErrorClass::MalformedOutput, why));
    }
    hide_json(&mut report, outcome.scratch.as_deref());
    // The stored report repeats these values indented, far larger than stdout for deep nesting.
    if crate::render::indented_len(&report, MAX_PROBE_INDENTED).is_none() {
        let why = format!(
            "probe JSON is over {} MiB once indented; return smaller or less deeply nested values",
            MAX_PROBE_INDENTED / (1024 * 1024)
        );
        return Err((ErrorClass::MalformedOutput, why));
    }
    if let Some(why) = report["load_error"].as_str() {
        let remedy = format!(
            "fix the fixture source: {}",
            redact_url(&rewrite(why, work))
        );
        return Err((ErrorClass::Collection, remedy));
    }
    Ok(report)
}

/// The probe report's `outputs`, one per input; another count is bad worker data (DEC-012).
pub fn probe_results(report: &Value, inputs: usize) -> Result<&[Value], (ErrorClass, String)> {
    match report["outputs"].as_array() {
        Some(outputs) if outputs.len() == inputs => Ok(outputs),
        Some(outputs) => Err((
            ErrorClass::MalformedOutput,
            format!(
                "probe JSON claims {} outputs for {inputs} inputs",
                outputs.len()
            ),
        )),
        None => Err((
            ErrorClass::Protocol,
            "probe JSON has the wrong shape".into(),
        )),
    }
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
    rewriter(root)(text)
}

/// `rewrite` for many strings: the root is resolved once, not once per string.
pub fn rewriter(root: &Path) -> impl Fn(&str) -> String + use<> {
    let mut spellings = vec![root.display().to_string()];
    if let Ok(canonical) = root.canonicalize() {
        spellings.push(canonical.display().to_string());
    }
    spellings.sort_by_key(|s| std::cmp::Reverse(s.len()));
    move |text| {
        spellings
            .iter()
            .fold(text.to_owned(), |out, s| replace_path(&out, s, "{work}"))
    }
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

/// A result file's text: a missing one is `protocol`, one over the cap or not UTF-8 is
/// `malformed_output`.
pub fn result_text(path: &Path) -> Result<String, ErrorClass> {
    let (bytes, over) = read_capped_bytes(path).map_err(|_| ErrorClass::Protocol)?;
    if over {
        return Err(ErrorClass::MalformedOutput);
    }
    String::from_utf8(bytes).map_err(|_| ErrorClass::MalformedOutput)
}

/// The last stderr line with `paths` replaced and URL logins redacted, at most 200 characters and
/// on one line; else the exit code.
pub fn cause(outcome: &RunOutcome, mut paths: Vec<(PathBuf, &str)>) -> String {
    // Longest first: one path may prefix another.
    paths.sort_by_key(|(p, _)| std::cmp::Reverse(p.as_os_str().len()));
    let line = outcome.stderr.lines().rev().find(|l| !l.trim().is_empty());
    line.map_or_else(
        || format!("exit {:?}, no stderr", outcome.exit.code),
        |l| {
            let text = paths.iter().fold(l.trim().to_owned(), |t, (path, name)| {
                replace_path(&t, &path.display().to_string(), name)
            });
            // Before the cut, which could drop the `@` that marks the userinfo.
            let text: String = redact_url(&text).chars().take(200).collect();
            crate::render::cell(&text)
        },
    )
}

/// Whether `json` is one document, nested no deeper than serde_json allows, in which no object
/// repeats a key. What sits under the key `opaque` is not looked into.
pub fn unique_keys(json: &str, opaque: Option<&str>) -> bool {
    let mut doc = serde_json::Deserializer::from_str(json);
    Unique(opaque)
        .deserialize(&mut doc)
        .and_then(|()| doc.end())
        .is_ok()
}

#[derive(Clone, Copy)]
struct Unique<'a>(Option<&'a str>);

impl<'de> DeserializeSeed<'de> for Unique<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Unique<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("JSON")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(self)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<Cow<str>>()? {
            if self.0 == Some(&*key) {
                map.next_value::<IgnoredAny>()?;
            } else {
                map.next_value_seed(self)?;
            }
            if !seen.insert(key) {
                return Err(A::Error::custom("repeated key"));
            }
        }
        Ok(())
    }
}

/// The deepest bracket nesting of JSON text.
fn depth(json: &str) -> usize {
    let (mut open, mut deepest, mut string, mut escaped) = (0usize, 0, false, false);
    for b in json.bytes() {
        match b {
            _ if escaped => escaped = false,
            b'\\' if string => escaped = true,
            b'"' => string = !string,
            b'[' | b'{' if !string => {
                open += 1;
                deepest = deepest.max(open);
            }
            b']' | b'}' if !string => open = open.saturating_sub(1),
            _ => {}
        }
    }
    deepest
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
            out.push(Input {
                rel,
                root: root.into(),
                source,
            });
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

/// Where a container mounts the run's scratch, and its work directory in it.
const SCRATCH: &str = "/scratch";
const WORK: &str = "/scratch/work";

/// The plan for `inv`: trusted-local, where the approved runner is the interpreter the adapter
/// resolved, or in the container of the `isolated` mapping.
fn plan(isolated: Option<&RunnerMapping>, inv: &Invocation) -> io::Result<Plan> {
    let Some(program) = inv.argv.first() else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty argv"));
    };
    let cwd = inv.cwd.display().to_string();
    let mut files = Vec::new();
    inputs(&inv.cwd, &inv.cwd, &mut files)?;
    let mut artifacts: Vec<PathBuf> = ARTIFACTS.iter().map(PathBuf::from).collect();
    let (tier, mapping) = match isolated {
        Some(mapping) => {
            artifacts.retain(|a| {
                let name = a.to_string_lossy();
                inv.argv.iter().any(|arg| arg.ends_with(&*name))
            });
            (Tier::Isolated, mapping.clone())
        }
        None => (
            Tier::TrustedLocal,
            RunnerMapping {
                id: Path::new(program)
                    .file_name()
                    .map_or_else(|| program.clone(), |n| n.to_string_lossy().into_owned()),
                program: program.clone(),
                image: None,
                deps: None,
                remedy: String::new(),
            },
        ),
    };
    Ok(Plan {
        kind: PlanKind::Run,
        tier,
        mapping,
        argv: inv.argv.iter().map(|a| map_arg(a, &cwd)).collect(),
        cwd: PathBuf::new(),
        inputs: files,
        env: inv.env.clone(),
        caps: Caps {
            wall_time: inv.timeout,
            stdout: OUTPUT_CAP,
            stderr: OUTPUT_CAP,
            ..Caps::default()
        },
        artifacts,
        untrusted_candidate: false,
    })
}

/// A result file that could not be written ends the run, so it is never read as absent or cut.
pub(crate) fn unwritten(ending: &mut exec::Ending, rel: &Path, error: &io::Error) {
    if ending.class.is_none() {
        ending.exit = ExitState {
            kind: ExitKind::InProcess,
            code: None,
        };
        ending.class = Some(ErrorClass::Internal);
        let rel = rel.display();
        ending.remedy = Some(format!("result file `{rel}` could not be written: {error}"));
    }
}

pub fn run(inv: &Invocation) -> io::Result<RunOutcome> {
    invoke(None, inv)
}

/// Runs `inv` trusted-local, or inside the container of the `isolated` mapping.
pub fn invoke(isolated: Option<&RunnerMapping>, inv: &Invocation) -> io::Result<RunOutcome> {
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
            garbled: false,
        });
    }
    let mut result = exec::run_plan(plan(isolated, inv)?, &super::context_staged(&inv.cwd));
    let mut ending = exec::ending(&result);
    // A refused run has no work directory, and rewriting an empty path would mangle every string.
    // `HOME`, `TMPDIR` and `XDG_*` sit beside the work directory, under the scratch root.
    let (work, scratch) = match isolated {
        Some(_) => (Some(PathBuf::from(WORK)), Some(PathBuf::from(SCRATCH))),
        None => {
            let work = Some(result.work_path.clone()).filter(|w| !w.as_os_str().is_empty());
            let scratch = work
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf);
            (work, scratch)
        }
    };
    // Written as collected: the adapters hide run paths in the strings they parse out.
    // By value: a result file can be far over `RESULT_CAP`, so only one copy of it is held.
    for artifact in std::mem::take(&mut result.artifacts) {
        let written = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(inv.cwd.join(&artifact.rel))
            .and_then(|mut file| file.write_all(&artifact.bytes));
        if let Err(e) = written {
            unwritten(&mut ending, &artifact.rel, &e);
        }
    }
    // A result file that was refused is never read as an empty result.
    if ending.class.is_none()
        && let Some(refused) = result.refused_artifacts.first()
    {
        ending.class = Some(ErrorClass::Protocol);
        ending.remedy = Some(format!(
            "result file `{}` was not collected: {}",
            refused.rel.display(),
            refused.reason
        ));
    }
    let scratch = scratch.as_deref();
    let mut outcome = RunOutcome::finished(&result, ending, argv, scratch);
    if let Some(work) = &work {
        outcome.stdout = rewrite(&outcome.stdout, work);
    }
    // An isolated remedy quotes Docker, whose paths are the host's: the container's mount point
    // is no random path there.
    if isolated.is_none() {
        outcome.remedy = outcome.remedy.map(|r| hide(&r, scratch));
    }
    Ok(outcome)
}

pub enum CaseOutcome {
    Passed,
    Failed { message: String, text: String },
    Errored { message: String, text: String },
    Skipped,
}

pub struct Case {
    /// `None` without a `name` attribute, as `pytest.exit` leaves one.
    pub name: Option<String>,
    pub classname: Option<String>,
    pub outcome: CaseOutcome,
}

/// Whether every tag is cheap to parse, found in one pass. The parser compares each attribute and
/// namespace with all the others, so thousands of them exhaust time or memory.
fn cheap_to_parse(xml: &str) -> bool {
    let mut rest = xml.as_bytes();
    while let Some(open) = rest.iter().position(|&b| b == b'<') {
        rest = &rest[open..];
        let section: Option<(&[u8], &[u8])> = [
            (&b"<!--"[..], &b"-->"[..]),
            (&b"<![CDATA["[..], &b"]]>"[..]),
            (&b"<?"[..], &b"?>"[..]),
        ]
        .into_iter()
        .find(|(start, _)| rest.starts_with(start));
        if let Some((start, end)) = section {
            let body = &rest[start.len()..];
            let Some(at) = body.windows(end.len()).position(|w| w == end) else {
                return false;
            };
            rest = &body[at + end.len()..];
            continue;
        }
        let (mut quote, mut attributes, mut end) = (None, 0, None);
        for (i, &b) in rest.iter().enumerate().skip(1) {
            match quote {
                Some(q) if b == q => quote = None,
                Some(_) => {}
                None => match b {
                    b'"' | b'\'' => quote = Some(b),
                    b'=' => attributes += 1,
                    b'>' => {
                        end = Some(i);
                        break;
                    }
                    b'x' if rest[i..].starts_with(b"xmlns") => return false,
                    _ => {}
                },
            }
        }
        match end {
            Some(i) if attributes <= MAX_ATTRIBUTES => rest = &rest[i + 1..],
            _ => return false,
        }
    }
    true
}

/// Refuses totals that the cases contradict. Only the root suite or its suites are summed; a suite may count
/// more tests than it has cases (subtests, a skip in teardown), and `pytest.exit` leaves a case
/// without a name that no total counts.
fn check_totals(doc: &roxmltree::Document) -> Result<(), ErrorClass> {
    let elements = |tag: &'static str| doc.descendants().filter(move |n| n.has_tag_name(tag));
    let named = elements("testcase")
        .filter(|n| n.has_attribute("name"))
        .count();
    // The root or its children only: looking up every suite's ancestors is quadratic.
    let root = doc.root_element();
    let suites = || {
        std::iter::once(root)
            .chain(root.children())
            .filter(|n| n.has_tag_name("testsuite"))
            .take(if root.has_tag_name("testsuite") {
                1
            } else {
                usize::MAX
            })
    };
    for (attribute, cases, at_least) in [
        ("tests", named, true),
        ("failures", elements("failure").count(), false),
        ("errors", 0, false),
    ] {
        let totals: Option<Vec<&str>> = suites().map(|n| n.attribute(attribute)).collect();
        let Some(totals) = totals.filter(|t| !t.is_empty()) else {
            continue;
        };
        let sum = totals
            .iter()
            .try_fold(0_usize, |sum, t| sum.checked_add(t.parse().ok()?))
            .ok_or(ErrorClass::Protocol)?;
        if sum < cases || (!at_least && sum != cases) {
            return Err(ErrorClass::Protocol);
        }
    }
    Ok(())
}

/// The message of the failure pytest adds to a test whose subtests failed.
fn counts_subtests(message: &str) -> bool {
    message
        .strip_prefix("contains ")
        .and_then(|m| {
            m.strip_suffix(" failed subtest")
                .or_else(|| m.strip_suffix(" failed subtests"))
        })
        .is_some_and(|n| n.parse::<u32>().is_ok())
}

/// Every `testcase` in a JUnit XML document. XML that does not parse (a DTD is refused, so no
/// entity ever expands) or would be costly to parse is `malformed_output`; another document, or
/// totals that contradict the cases, is `protocol`.
pub fn parse_junit(xml: &str) -> Result<Vec<Case>, ErrorClass> {
    if !cheap_to_parse(xml) {
        return Err(ErrorClass::MalformedOutput);
    }
    let doc = roxmltree::Document::parse(xml).map_err(|_| ErrorClass::MalformedOutput)?;
    if !matches!(
        doc.root_element().tag_name().name(),
        "testsuites" | "testsuite"
    ) {
        return Err(ErrorClass::Protocol);
    }
    // A verdict outside its case would be lost, and the case would pass.
    if doc.descendants().any(|n| {
        (n.has_tag_name("failure") || n.has_tag_name("error"))
            && !n.parent().is_some_and(|p| p.has_tag_name("testcase"))
    }) {
        return Err(ErrorClass::Protocol);
    }
    let (mut cases, mut repeated) = (Vec::new(), 0);
    for node in doc.descendants().filter(|n| n.has_tag_name("testcase")) {
        let children = |tag: &'static str| node.children().filter(move |c| c.has_tag_name(tag));
        let detail = |c: roxmltree::Node| {
            let message = c.attribute("message").unwrap_or_default().to_owned();
            let text: String = c
                .children()
                .filter(|t| t.is_text())
                .filter_map(|t| t.text())
                .collect();
            (message, text)
        };
        let outcomes = if let Some((message, text)) = children("error").next().map(detail) {
            vec![CaseOutcome::Errored { message, text }]
        } else {
            // One per failed subtest, so that a dropped one is noticed. The one pytest adds for
            // the test itself would stand in for a failure that is gone, so it counts only alone.
            let alone = children("failure").nth(1).is_none();
            let failed: Vec<_> = children("failure")
                .map(detail)
                .filter(|(message, _)| alone || !counts_subtests(message))
                .map(|(message, text)| CaseOutcome::Failed { message, text })
                .collect();
            if !failed.is_empty() {
                failed
            } else if children("skipped").next().is_some() {
                vec![CaseOutcome::Skipped]
            } else {
                vec![CaseOutcome::Passed]
            }
        };
        let (name, classname) = (node.attribute("name"), node.attribute("classname"));
        // The copies of a name stay within one result file, however often it failed.
        let id = name.map_or(0, str::len) + classname.map_or(0, str::len);
        repeated += (outcomes.len() - 1).saturating_mul(id);
        if repeated as u64 > RESULT_CAP {
            return Err(ErrorClass::MalformedOutput);
        }
        cases.extend(outcomes.into_iter().map(|outcome| Case {
            name: name.map(str::to_owned),
            classname: classname.map(str::to_owned),
            outcome,
        }));
    }
    // pytest counts a failed test with a teardown error in ways the cases do not show.
    if !cases
        .iter()
        .any(|c| matches!(c.outcome, CaseOutcome::Errored { .. }))
    {
        check_totals(&doc)?;
    }
    Ok(cases)
}

/// Adds the note for failed tests past the cap; `tests_failed` and `failing_test_ids` keep them.
pub fn note_omitted(obs: &mut Observation) {
    let omitted = (obs.tests_failed as usize).saturating_sub(obs.failures.len());
    if omitted > 0 {
        let note = format!("({omitted} more failures not recorded)");
        obs.failures.push(Failure {
            test_id: note.clone(),
            assertion: String::new(),
            location: String::new(),
            message: note,
        });
    }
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
        // One case per failed subtest; their copies of a long name stay within one result file.
        let failed = |name: &str| {
            let subtests = "<failure message=\"a\"/><failure message=\"b\"/><failure/>";
            parse_junit(&format!(
                "<testsuite><testcase name=\"{name}\">{subtests}</testcase></testsuite>"
            ))
        };
        let cases = failed("t").unwrap();
        assert_eq!(cases.len(), 3);
        assert!(cases.iter().all(|c| c.name.as_deref() == Some("t")));
        let long = "n".repeat(RESULT_CAP as usize / 2 + 1);
        assert!(matches!(failed(&long), Err(ErrorClass::MalformedOutput)));
        // With no other failure, pytest's line about the subtests is the failure.
        let alone = "<testsuite><testcase name=\"t\"><failure message=\"contains 1 failed subtest\"/></testcase></testsuite>";
        assert!(matches!(
            &parse_junit(alone).unwrap()[..],
            [Case {
                outcome: CaseOutcome::Failed { .. },
                ..
            }]
        ));
    }

    #[test]
    fn a_refused_result_file_is_named() {
        crate::runtime::temp_home();
        let work = work_dir().unwrap();
        let link = "ln -s /etc/hostname junit.xml";
        let outcome = invoke(
            None,
            &Invocation {
                argv: ["/bin/sh", "-c", link].map(String::from).into(),
                env: vec![("PATH".into(), "/usr/bin:/bin".into())],
                cwd: work.path().to_path_buf(),
                timeout: Duration::from_secs(30),
            },
        )
        .unwrap();
        assert_eq!(outcome.class, Some(ErrorClass::Protocol));
        let remedy = outcome.remedy.unwrap();
        assert!(remedy.contains("`junit.xml` was not collected"), "{remedy}");
    }

    #[test]
    fn only_a_program_that_cannot_start_asks_for_provisioning() {
        let blocked = |remedy: &str| {
            let mut outcome = probe_outcome(0, "");
            outcome.class = Some(ErrorClass::Internal);
            outcome.remedy = Some(remedy.into());
            let provision = |why: &str| format!("{why}; provision");
            Unavailable::blocked(&outcome, provision).unwrap().remedy
        };
        assert_eq!(
            blocked("cannot start py: gone"),
            "cannot start py: gone; provision"
        );
        let full = "cannot prepare scratch: No space left on device";
        assert_eq!(blocked(full), full);
    }

    #[test]
    fn hide_replaces_whole_path_components_only() {
        let root = Path::new("/scratch");
        let said = "/scratch/work/a '/scratch' /scratch: /scratch. file:///scratch/tmp";
        assert_eq!(
            hide(said, Some(root)),
            "{work}/a '{scratch}' {scratch}: {scratch}. file://{scratch}/tmp"
        );
        let kept = "/scratch-data/x /data/scratch /scratched /scratch.bak /scratch_1 é/scratch";
        assert_eq!(hide(kept, Some(root)), kept);
        assert_eq!(hide("/scratch/workshop", Some(root)), "{scratch}/workshop");
        // A trusted-local root is unique, so escaped output (`\n/tmp/...`) hides it too.
        let root = Path::new("/tmp/bh-work-a1");
        let said = r"\n/tmp/bh-work-a1/work/x /tmp/bh-work-a1s";
        assert_eq!(hide(said, Some(root)), r"\n{work}/x {scratch}s");
        // So is one below the isolated root's own path.
        let root = Path::new("/scratch/u/tmp/bh-work-a1");
        let said = r"\n/scratch/u/tmp/bh-work-a1/work/x";
        assert_eq!(hide(said, Some(root)), r"\n{work}/x");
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
            garbled: false,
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
        // `TMPDIR` may be reached through a link; `real` is the canonical spelling here.
        let base = dir.path().canonicalize().unwrap();
        let real = base.join("real");
        let link = base.join("link");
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
        let mode = fs::metadata(work.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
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
