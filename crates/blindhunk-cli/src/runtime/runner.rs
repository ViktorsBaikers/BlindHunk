use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use blindhunk_core::report::{ErrorClass, ExitKind, ExitState, Observation};
use serde_json::Value;
use tempfile::TempDir;

use super::cancel;

/// Largest captured stdout or stderr; a child writing more is killed and reported as oversized.
pub const OUTPUT_CAP: u64 = 16 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(10);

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

/// The error class a run's exit state forces before any output is read.
pub fn forced(outcome: &RunOutcome) -> Option<ErrorClass> {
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

/// Copies a finished run's argv, exit state and duration onto `obs`.
pub fn record(outcome: &RunOutcome, obs: &mut Observation) {
    obs.argv = outcome.argv.clone();
    obs.exit_state = outcome.exit.clone();
    obs.duration_ms = outcome.duration_ms;
}

/// The probe's JSON report, or the class and remedy for exit != 0, non-JSON stdout or a `load_error`.
pub fn probe_report(outcome: &RunOutcome, work: &Path) -> Result<Value, (ErrorClass, String)> {
    let report: Option<Value> = (outcome.exit.code == Some(0))
        .then(|| serde_json::from_str(&outcome.stdout).ok())
        .flatten();
    let Some(report) = report else {
        return Err((ErrorClass::Protocol, "probe printed no valid JSON".into()));
    };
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

fn kill_group(pgid: u32) {
    // SAFETY: plain `kill(2)` on a process group this runner created; no memory is shared.
    unsafe {
        libc::kill(-(pgid as libc::pid_t), libc::SIGKILL);
    }
}

/// Reads at most `OUTPUT_CAP` bytes; the flag says the file held more.
pub fn read_capped_bytes(path: &Path) -> io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(OUTPUT_CAP + 1)
        .read_to_end(&mut bytes)?;
    let over = bytes.len() as u64 > OUTPUT_CAP;
    bytes.truncate(OUTPUT_CAP as usize);
    Ok((bytes, over))
}

/// Like `read_capped_bytes`, decoding lossily; for process output only.
pub fn read_capped(path: &Path) -> io::Result<(String, bool)> {
    let (bytes, over) = read_capped_bytes(path)?;
    Ok((String::from_utf8_lossy(&bytes).into_owned(), over))
}

fn exit_state(status: ExitStatus) -> ExitState {
    match status.code() {
        Some(code) => ExitState {
            kind: ExitKind::Exited,
            code: Some(code),
        },
        None => ExitState {
            kind: ExitKind::Signaled,
            code: status.signal(),
        },
    }
}

fn ended(kind: ExitKind) -> ExitState {
    ExitState { kind, code: None }
}

/// The group leader; dropping it before `finish` kills the group so no child outlives an error.
struct Leader {
    child: Child,
    reaped: bool,
}

impl Leader {
    /// True once the leader has exited; it stays an unreaped zombie, so its group id stays pinned.
    fn exited(&self) -> io::Result<bool> {
        // SAFETY: a zeroed `siginfo_t` is a valid out-parameter that `waitid` only writes.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        // SAFETY: `info` outlives the call and the id names our own unreaped child.
        let rc =
            unsafe { libc::waitid(libc::P_PID, self.child.id() as libc::id_t, &mut info, flags) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `waitid` succeeded and `info` was zeroed first, so `si_pid` is initialised
        // (zero when no child changed state).
        Ok(unsafe { info.si_pid() } != 0)
    }

    /// Kills the whole group while the leader still pins its id, then reaps the leader.
    fn finish(&mut self) -> io::Result<ExitStatus> {
        kill_group(self.child.id());
        let status = self.child.wait();
        self.reaped = true;
        status
    }
}

impl Drop for Leader {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.finish();
        }
    }
}

pub fn run(inv: &Invocation) -> io::Result<RunOutcome> {
    let argv: Vec<String> = inv.argv.iter().map(|a| rewrite(a, &inv.cwd)).collect();
    let mut outcome = RunOutcome {
        argv,
        exit: ended(ExitKind::Cancelled),
        stdout: String::new(),
        stderr: String::new(),
        oversized: false,
        duration_ms: 0,
    };
    if cancel::requested() {
        return Ok(outcome);
    }
    let Some((program, args)) = inv.argv.split_first() else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty argv"));
    };
    let capture = tempfile::Builder::new().prefix("bh-out-").tempdir()?;
    let (out_path, err_path) = (capture.path().join("stdout"), capture.path().join("stderr"));
    let started = Instant::now();
    let mut leader = Leader {
        child: Command::new(program)
            .args(args)
            .env_clear()
            .envs(inv.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&inv.cwd)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(File::create(&out_path)?)
            .stderr(File::create(&err_path)?)
            .spawn()?,
        reaped: false,
    };
    let too_big = |path: &Path| fs::metadata(path).is_ok_and(|m| m.len() > OUTPUT_CAP);
    outcome.exit = loop {
        if leader.exited()? {
            break exit_state(leader.finish()?);
        }
        if cancel::requested() {
            leader.finish()?;
            break ended(ExitKind::Cancelled);
        }
        if started.elapsed() >= inv.timeout {
            leader.finish()?;
            break ended(ExitKind::Timeout);
        }
        if too_big(&out_path) || too_big(&err_path) {
            leader.finish()?;
            outcome.oversized = true;
            break ended(ExitKind::Signaled);
        }
        sleep(POLL);
    };
    outcome.duration_ms = started.elapsed().as_millis() as u64;
    let (stdout, over_out) = read_capped(&out_path)?;
    let (stderr, over_err) = read_capped(&err_path)?;
    outcome.oversized |= over_out || over_err;
    outcome.stdout = rewrite(&stdout, &inv.cwd);
    outcome.stderr = rewrite(&stderr, &inv.cwd);
    Ok(outcome)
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
