//! Docker CLI backend. A plan runs in a container made from a digest-pinned image: no network
//! (`Prepare` plans excepted), a read-only root, all capabilities dropped, a non-root user and a
//! tmpfs scratch. The container idles under `--init`; the plan runs through `docker exec`. Every
//! container carries the label `blindhunk.run=<run id>` and is removed by that label on every
//! path: normal end, timeout, cancellation, refusal and panic. A plan that ended by itself is
//! judged against its caps (`attrib`) before the container goes.
//!
//! Contract for in-process spawners: the docker CLI is spawned without `setsid`, so it stays in
//! this process's session and the trusted-local sweep never mistakes it for an orphan.

pub mod attrib;
pub mod images;
pub mod tar;

use crate::audit;
use crate::drain::{CUT, Drain};
use crate::env::child_env;
use crate::local::procfs;
use crate::outcome::{
    Artifact, Backend, Cap, CapRecord, CapStatus, CapabilityCheck, CapabilityRow, Execution,
    ISOLATED_NOTE, ISOLATED_RISKS, JOURNAL_FAILED, Refusal, RefusalCode, RunResult, Skipped, Start,
    Termination, leftover, note_leftover,
};
use crate::plan::{Context, DEFAULT_CPU_RATE, Plan, PlanKind, resolve_argv};
use crate::scratch::{self, Mode, Scratch};
use attrib::Attribution;
use images::Image;
use serde_json::Value;
use std::cell::Cell;
use std::collections::HashMap;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Marks a dependency directory the preparation phase finished.
pub const PREPARED_STAMP: &str = ".blindhunk-prepared";

const CONTROL_LIMIT: Duration = Duration::from_secs(30);
const PULL_LIMIT: Duration = Duration::from_secs(600);
const CONTROL_CAP: u64 = 4 << 20;
const ERR_CAP: u64 = 64 << 10;
const POLL: Duration = Duration::from_millis(100);
const SLICE: Duration = Duration::from_millis(5);
const LABEL: &str = "blindhunk.run";
const NOBODY: &str = "65534:65534";
const MKDIR: &str = "/bin/mkdir";
const CP: &str = "/bin/cp";
const XDG: [&str; 5] = ["config", "cache", "data", "state", "runtime"];
/// Both `df` calls share this: judging a plan that ended by itself takes at most this long. Setup
/// before the plan, artifact collection and container removal are not in it: collection shares one
/// `CONTROL_LIMIT`, and every other docker call has its own.
const ATTRIB_LIMIT: Duration = Duration::from_secs(5);
/// GNU `tar` pads its output to a multiple of this.
const RECORD: u64 = 10_240;
const NOT_IN_TIME: &str = "not collected: artifact collection passed its 30 s limit";
const AFTER_CAP: &str = "not collected: an artifact cap ended collection";
// The plan's processes run as `NOBODY` and can outlive its root: another uid keeps them from
// signalling, or writing into, the `df` that judges them.
const READER: &str = "65533:65533";

/// What a docker call printed. `code` is `None` when the CLI was killed by a signal.
pub struct Output {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Standard output was longer than the call's cap and was cut.
    pub truncated: bool,
    /// False when stdout was still held open and so may be cut short.
    pub complete: bool,
}

/// Kills and reaps its child when dropped, so no path leaves a docker client behind.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The one place a docker process starts: argv only, the control env and nothing else, its own
/// process group (no `setsid`), and one `tool:docker` spawn-log line per process that started.
/// A terminal's Ctrl-C therefore reaches only BlindHunk, and the client dies when its parent does.
fn spawn(ctx: &Context, args: &[String]) -> io::Result<Child> {
    let mut command = Command::new(&ctx.docker.program);
    command.process_group(0);
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `getpid` has no arguments and no failure mode.
        let parent = unsafe { libc::getpid() };
        // SAFETY: the closure makes only async-signal-safe calls.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // It may have ended before the call.
                if libc::getppid() != parent {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Ok(())
            });
        }
    }
    let child = command
        .args(args)
        .env_clear()
        .envs(ctx.docker.env.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut argv = vec![ctx.docker.program.to_string_lossy().into_owned()];
    argv.extend_from_slice(args);
    audit::record("tool:docker", &argv);
    Ok(child)
}

fn pipes(child: &mut Child, out_cap: u64, err_cap: u64) -> io::Result<(Drain, Drain)> {
    let missing = || io::Error::other("docker pipe missing");
    let stdout = child.stdout.take().ok_or_else(missing)?;
    let stderr = child.stderr.take().ok_or_else(missing)?;
    Ok((
        Drain::start(stdout, out_cap)?,
        Drain::start(stderr, err_cap)?,
    ))
}

/// `time` from now, and the time that applied: one too large for the clock is limited, not a panic.
fn after(time: Duration) -> (Instant, Duration) {
    let now = Instant::now();
    let limited = (now + CONTROL_LIMIT, CONTROL_LIMIT);
    now.checked_add(time).map_or(limited, |end| (end, time))
}

/// When the cleanup calls that start now must all have ended.
fn cleanup_end(ctx: &Context) -> Instant {
    after(ctx.cancel_cleanup).0
}

/// What may end a docker call before its own limit.
#[derive(Clone, Copy)]
enum Watch<'a> {
    /// `Interrupted` once cancellation is requested.
    Cancel,
    /// A cleanup call: it outlives a cancel, but from then, or from the deadline already set for
    /// a stopped or capped run, every call sharing the cell ends at the same instant.
    Cleanup(&'a Cell<Option<Instant>>),
}

impl Watch<'_> {
    fn check(self, ctx: &Context) -> io::Result<()> {
        match self {
            Watch::Cancel if (ctx.cancel)() => {
                Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
            }
            Watch::Cleanup(cut) => {
                if cut.get().is_none() && (ctx.cancel)() {
                    cut.set(Some(cleanup_end(ctx)));
                }
                match cut.get() {
                    Some(at) if Instant::now() >= at => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the cleanup deadline of a stopped run passed",
                    )),
                    _ => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }
}

/// What one drain read, whether it passed its cap and whether it was read to its end.
type Taken = (Vec<u8>, bool, bool);

/// Takes the output of a client that is done. Waits at most 2 s for both pipes, and not past the
/// cleanup deadline beyond what reading an already written pipe takes. A cancel, or the run's own
/// output past its cap (`of_run`), that shows only meanwhile starts that deadline here; only a
/// setup call (`Watch::Cancel`) stops waiting at a cancel or its cap.
fn gather(ctx: &Context, out: Drain, err: Drain, watch: Watch, of_run: bool) -> (Taken, Taken) {
    let began = Instant::now();
    let long = began + Duration::from_secs(2);
    let short = began + Duration::from_millis(100);
    while !(out.finished() && err.finished()) {
        let capped = out.exceeded() || err.exceeded();
        let end = match watch {
            Watch::Cancel if capped || (ctx.cancel)() => short,
            Watch::Cancel => long,
            Watch::Cleanup(cut) => {
                if of_run && capped && cut.get().is_none() {
                    cut.set(Some(cleanup_end(ctx)));
                }
                // A cancel starts the deadline in here.
                let _ = watch.check(ctx);
                cut.get().map_or(long, |by| long.min(by).max(short))
            }
        };
        if Instant::now() >= end {
            break;
        }
        std::thread::sleep(SLICE);
    }
    let now = Instant::now();
    (out.finish(now), err.finish(now))
}

/// `watch` ends the call early. Output past `cap` stops the client, with no exit code and
/// `truncated` set.
fn call(
    ctx: &Context,
    args: &[String],
    limit: Duration,
    cap: u64,
    watch: Watch,
) -> io::Result<Output> {
    watch.check(ctx)?;
    let child = spawn(ctx, args)?;
    answer(ctx, args, child, limit, cap, watch)
}

/// The rest of `call` for a client that has started; it is killed and reaped on every error.
fn answer(
    ctx: &Context,
    args: &[String],
    child: Child,
    limit: Duration,
    cap: u64,
    watch: Watch,
) -> io::Result<Output> {
    let mut child = Proc(child);
    let (out, err) = pipes(&mut child.0, cap, ERR_CAP)?;
    // The message below names the limit that applied.
    let (end, limit) = after(limit);
    let status = loop {
        if let Some(status) = child.0.try_wait()? {
            break status;
        }
        // Nothing past the cap is kept, and a `tar` over a sparse file streams for minutes.
        if out.exceeded() {
            child.0.kill()?;
            break child.0.wait()?;
        }
        watch.check(ctx)?;
        if Instant::now() >= end {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "docker {} ran past {} s",
                    args.first().map_or("", String::as_str),
                    limit.as_secs()
                ),
            ));
        }
        std::thread::sleep(SLICE);
    };
    let ((stdout, truncated, complete), (stderr, ..)) = gather(ctx, out, err, watch, false);
    Ok(Output {
        code: status.code(),
        stdout,
        stderr,
        truncated,
        complete,
    })
}

/// Runs one docker control call: argv only, the injected control env, the `DockerCli::limit` (the
/// child is killed and reaped past it, or on cancel) and one `tool:docker` spawn-log line.
pub fn docker<S: AsRef<str>>(ctx: &Context, args: &[S]) -> io::Result<Output> {
    let args: Vec<String> = args.iter().map(|a| a.as_ref().to_string()).collect();
    call(ctx, &args, ctx.docker.limit, CONTROL_CAP, Watch::Cancel)
}

// A copy of blindhunk-repo's `redact_url`: the runner depends on no workspace crate (DEC-007).
pub(crate) fn redact_url(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let mut end = tail
            .find(|c: char| c == '/' || c.is_whitespace())
            .unwrap_or(tail.len());
        // A last `:` before `//` begins the next `://`.
        if tail[..end].ends_with(':') && tail[end..].starts_with("//") {
            end -= 1;
        }
        let (authority, after) = tail.split_at(end);
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("[REDACTED]");
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// First line of what Docker said, for a person: redacted before it is cut.
fn said(bytes: &[u8]) -> String {
    first_line(redact_url(&String::from_utf8_lossy(bytes)).as_bytes())
}

/// First line of `bytes`, at most 200 characters.
fn first_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    line.trim().chars().take(200).collect()
}

fn describe(out: &Output) -> String {
    let status = out
        .code
        .map_or("killed by a signal".into(), |c| format!("exit {c}"));
    match said(&out.stderr) {
        line if line.is_empty() => status,
        line => format!("{status}: {line}"),
    }
}

/// A setup call: it must succeed, and cancellation interrupts it.
fn control(ctx: &Context, args: &[String]) -> Result<Output, String> {
    let answered = call(ctx, args, ctx.docker.limit, CONTROL_CAP, Watch::Cancel);
    succeeded(args, answered)
}

/// The verdict of a setup call on what came back.
fn succeeded(args: &[String], answered: io::Result<Output>) -> Result<Output, String> {
    match answered {
        // Said as the setup call's, so it does not read as the run's own output cap.
        Ok(out) if out.truncated => Err(format!(
            "the setup call `docker {}` printed more than {} MiB",
            args.first().map_or("", String::as_str),
            CONTROL_CAP >> 20
        )),
        Ok(out) if out.code == Some(0) => Ok(out),
        Ok(out) => Err(describe(&out)),
        Err(e) => Err(e.to_string()),
    }
}

/// The id `docker create` printed, or why there is none and, if its client started, whether the
/// way it ended already shows that the daemon may still be at it: killed, or a status above 128.
/// A lower status does not show a refusal, because the client catches SIGTERM and exits by
/// itself; `go` also asks about a cancel.
fn make(ctx: &Context, create: &[String]) -> Result<String, (String, Option<bool>)> {
    let child = Watch::Cancel
        .check(ctx)
        .and_then(|()| spawn(ctx, create))
        .map_err(|e| (e.to_string(), None))?;
    let out = answer(
        ctx,
        create,
        child,
        ctx.docker.limit,
        CONTROL_CAP,
        Watch::Cancel,
    )
    .map_err(|e| (e.to_string(), Some(true)))?;
    let broken = out.code.is_none_or(|code| code > 128);
    succeeded(create, Ok(out))
        .and_then(|out| {
            let id = first_line(&out.stdout);
            let hex = !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit());
            hex.then_some(id)
                .ok_or_else(|| "docker create printed no container id".to_string())
        })
        .map_err(|why| (why, Some(broken)))
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| (*p).to_string()).collect()
}

fn row(name: &str, result: Result<String, String>) -> CapabilityRow {
    let (ok, detail) = match result {
        Ok(detail) => (true, detail),
        Err(detail) => (false, detail),
    };
    CapabilityRow {
        name: name.into(),
        ok,
        detail,
    }
}

fn mount_src(path: &Path) -> Result<&str, String> {
    let text = path.to_str().ok_or("path is not UTF-8")?;
    // A comma or newline would add mount options to the `--mount` value.
    if !path.is_absolute() || text.contains([',', '\n']) {
        return Err(format!("{text} is not an absolute path without commas"));
    }
    Ok(text)
}

fn image_ref(plan: &Plan) -> Result<&str, String> {
    let image = plan
        .mapping
        .image
        .as_ref()
        .ok_or("the runner mapping names no image")?;
    if !images::is_pinned(&image.0) {
        return Err(format!("{} is not digest-pinned", image.0));
    }
    Ok(&image.0)
}

fn deps_ready(plan: &Plan) -> Result<String, String> {
    match (plan.kind, &plan.mapping.deps) {
        (PlanKind::Run, None) => Ok("no prepared dependencies required".into()),
        (PlanKind::Prepare, None) => {
            Err("a preparation plan needs an output directory in mapping.deps".into())
        }
        (kind, Some(deps)) => {
            let shown = mount_src(deps)?;
            let ready = match kind {
                PlanKind::Run => deps.join(PREPARED_STAMP).is_file(),
                PlanKind::Prepare => deps.is_dir(),
            };
            match (ready, kind) {
                (true, PlanKind::Run) => Ok(format!("{shown} holds {PREPARED_STAMP}")),
                (true, PlanKind::Prepare) => Ok(format!("{shown} is the output directory")),
                (false, PlanKind::Run) => Err(format!("{shown} lacks {PREPARED_STAMP}")),
                (false, PlanKind::Prepare) => Err(format!("{shown} is not a directory")),
            }
        }
    }
}

/// The recorded pre-create checks: the daemon answers, the pinned image is present locally and
/// the dependencies are prepared. Stops at the first failing row. Never pulls or installs.
pub fn capability_check(plan: &Plan, ctx: &Context) -> CapabilityCheck {
    let mut checks = Vec::new();
    let daemon = control(ctx, &args(&["version", "--format", "{{.Server.Version}}"]))
        .map(|out| format!("server {}", said(&out.stdout)));
    checks.push(row("docker", daemon));
    if checks[0].ok {
        let image = image_ref(plan).and_then(|reference| {
            match docker(ctx, &["image", "inspect", "--format", "{{.Id}}", reference]) {
                Ok(out) if out.code == Some(0) => Ok(format!("{reference} is present locally")),
                Ok(out) => Err(format!(
                    "{reference} is absent locally ({})",
                    describe(&out)
                )),
                Err(e) => Err(e.to_string()),
            }
        });
        checks.push(row("image", image));
    }
    if checks.iter().all(|c| c.ok) {
        checks.push(row("deps", deps_ready(plan)));
    }
    CapabilityCheck {
        passed: checks.iter().all(|c| c.ok),
        checks,
    }
}

/// What to change when a limit kept the container from being made or verified: docker's words for
/// a limit it cannot set, or `verify`'s for one it did not record.
fn limit_fix(detail: &str, default_rate: bool) -> Option<&'static str> {
    // The default is refused only when `docker info` gave no count to lower it by.
    let cpus = if default_rate {
        "give Docker at least 2 CPUs, or make `docker info` work"
    } else {
        "lower the cpu_rate cap to the Docker host's CPU count or less"
    };
    [
        ("range of CPUs", cpus),
        (
            "Minimum memory limit",
            "raise the memory cap to at least 6 MiB",
        ),
        (
            "swap is not capped",
            "enable cgroup swap accounting on the Docker host so the memory cap also bounds swap",
        ),
        (
            "the memory limit differs",
            "set a nonzero memory cap on a Docker host with the cgroup memory controller",
        ),
        (
            "the process limit differs",
            "set a nonzero processes cap on a Docker host with the cgroup pids controller",
        ),
        (
            "the cpu rate differs",
            "set a nonzero cpu_rate cap on a Docker host with the cgroup cpu controller",
        ),
        (
            "the tmpfs mounts differ",
            "set nonzero scratch_bytes and scratch_files caps",
        ),
    ]
    .into_iter()
    .find_map(|(sign, fix)| detail.contains(sign).then_some(fix))
}

/// `isolation_unavailable` for the first failing row. A missing image or dependency is fixed by
/// the mapping's own command, a limit by changing it; a backend failure needs Docker first.
fn refusal(plan: &Plan, check: &CapabilityCheck) -> Refusal {
    let failed = check.checks.iter().find(|c| !c.ok);
    let name = failed.map_or("", |c| c.name.as_str());
    let default_rate = plan.caps.cpu_rate.is_none();
    let fix = failed.and_then(|c| limit_fix(&c.detail, default_rate));
    let remedy = if matches!(name, "image" | "deps") {
        plan.mapping.remedy.clone()
    } else if let Some(fix) = fix {
        format!("{fix}, then run {}", plan.mapping.remedy)
    } else if let Some(failed) = failed.filter(|c| c.name != "docker") {
        // `docker version` answered, so Docker runs: the failed step and what it said.
        let said: String = failed.detail.chars().take(240).collect();
        format!(
            "the {name} step failed ({said:?}); fix what Docker reports, then run {}",
            plan.mapping.remedy
        )
    } else {
        // A socket this user may not use is not a missing or stopped Docker.
        let denied = "permission denied while trying to connect";
        let fix = if failed.is_some_and(|c| c.detail.contains(denied)) {
            "your user may not use the Docker socket; join the `docker` group (root-equivalent)"
        } else {
            "install or start Docker so that docker version succeeds"
        };
        format!("{fix}, then run {}", plan.mapping.remedy)
    };
    Refusal {
        code: RefusalCode::IsolationUnavailable,
        remedy,
        diagnostics: failed
            .map(|c| format!("{}: {}", c.name, c.detail))
            .into_iter()
            .collect(),
    }
}

fn container_name(run_id: &str) -> String {
    format!("bh-{run_id}")
}

/// A docker-safe name part: it ends up in a container name and a label value.
pub(crate) fn valid_id(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// Removes every container labelled with `run_id` and verifies none is left. Label equality only:
/// a container that does not carry the run's label is never touched.
#[cfg(any(test, feature = "test-hooks"))]
pub fn remove_by_label(ctx: &Context, run_id: &str) -> io::Result<()> {
    sweep(ctx, run_id, Watch::Cleanup(&Cell::new(None)))
        .map(drop)
        .map_err(Unswept::into_error)
}

/// Why a sweep left containers behind.
pub(crate) enum Unswept {
    /// The daemon did not list them, or a call did not end in time: the next call would not either.
    Daemon(io::Error),
    /// The containers of this run would not go.
    Containers(io::Error),
}

impl Unswept {
    pub(crate) fn into_error(self) -> io::Error {
        match self {
            Self::Daemon(e) | Self::Containers(e) => e,
        }
    }
}

/// The sweep of a recovering start: every call ends by `end` or on cancel.
pub(crate) fn sweep_by(ctx: &Context, run_id: &str, end: Instant) -> Result<bool, Unswept> {
    sweep_with(run_id, |args| {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Docker did not answer in time",
            ));
        }
        call(ctx, args, left, CONTROL_CAP, Watch::Cancel)
    })
}

/// The id of the daemon that answers, asked before `end`.
pub(crate) fn daemon_id(ctx: &Context, end: Instant) -> Result<String, String> {
    let left = end.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("Docker did not answer in time".into());
    }
    let asked = args(&["info", "--format", "{{.ID}}"]);
    let out = call(ctx, &asked, left, CONTROL_CAP, Watch::Cancel).map_err(|e| e.to_string())?;
    let id = first_line(&out.stdout);
    match out.code {
        Some(0) if !id.is_empty() => Ok(id),
        _ => Err(describe(&out)),
    }
}

/// How long the label must stay empty after a failed create.
const QUIET: Duration = Duration::from_secs(2);

/// Removes whatever carries the run label until it has stayed empty for `QUIET`, at most for
/// `CONTROL_LIMIT`. False when the cleanup deadline ended the watch first.
fn quiesce(container: &Container) -> io::Result<bool> {
    let end = Instant::now() + CONTROL_LIMIT;
    let mut since = Instant::now();
    while since.elapsed() < QUIET && Instant::now() < end {
        if Watch::Cleanup(&container.cut).check(container.ctx).is_err() {
            return Ok(false);
        }
        if container.sweep()? {
            since = Instant::now();
        }
        std::thread::sleep(SLICE);
    }
    Ok(true)
}

/// `remove_by_label`, reporting whether anything was removed.
#[cfg(any(test, feature = "test-hooks"))]
fn sweep(ctx: &Context, run_id: &str, watch: Watch) -> Result<bool, Unswept> {
    sweep_with(run_id, |args| {
        call(ctx, args, ctx.docker.limit, CONTROL_CAP, watch)
    })
}

/// One listing, removal and listing again, each made by `run`.
fn sweep_with(
    run_id: &str,
    run: impl Fn(&[String]) -> io::Result<Output>,
) -> Result<bool, Unswept> {
    if !valid_id(run_id) {
        return Err(Unswept::Containers(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("run id {run_id:?} is not a docker-safe name"),
        )));
    }
    let filter = format!("label={LABEL}={run_id}");
    let list = || -> Result<Vec<String>, Unswept> {
        let out = run(&args(&[
            "ps",
            "-a",
            "-q",
            "--no-trunc",
            "--filter",
            &filter,
        ]))
        .map_err(Unswept::Daemon)?;
        if out.code != Some(0) {
            return Err(Unswept::Daemon(io::Error::other(describe(&out))));
        }
        // Nothing listed means nothing left only when the whole listing was read.
        if !out.complete {
            return Err(Unswept::Daemon(io::Error::new(
                io::ErrorKind::TimedOut,
                "the output of docker ps was not read to its end in time",
            )));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        Ok(text
            .lines()
            .map(str::trim)
            .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(String::from)
            .collect())
    };
    let ids = list()?;
    if ids.is_empty() {
        return Ok(false);
    }
    let mut rm = args(&["rm", "-f"]);
    rm.extend(ids);
    let out = run(&rm).map_err(Unswept::Daemon)?;
    if !list()?.is_empty() {
        return Err(Unswept::Containers(io::Error::other(format!(
            "a container with label {LABEL}={run_id} is still present ({})",
            describe(&out)
        ))));
    }
    Ok(true)
}

/// Pulls a pinned image. The only pull site, called by the preparation phase and never by a run.
pub fn pull(ctx: &Context, image: &Image) -> io::Result<()> {
    if !images::is_pinned(image.reference) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "images are pulled by digest only",
        ));
    }
    let out = call(
        ctx,
        &args(&["pull", "--quiet", image.reference]),
        PULL_LIMIT,
        CONTROL_CAP,
        Watch::Cancel,
    )?;
    match out.code {
        Some(0) => Ok(()),
        _ => Err(io::Error::other(describe(&out))),
    }
}

/// Removes the run's containers when dropped unless `remove` already did, so a panic or an early
/// return cannot leave one behind.
struct Container<'a> {
    ctx: &'a Context,
    clean: bool,
    /// The deadline all cleanup calls share once the run is cancelled, timed out or capped, or a
    /// cap could not be measured.
    cut: Cell<Option<Instant>>,
    /// A sweep has seen a container of this run.
    found: Cell<bool>,
}

impl Container<'_> {
    fn remove(&mut self) -> io::Result<()> {
        if self.clean {
            return Ok(());
        }
        self.sweep()?;
        self.clean = true;
        Ok(())
    }

    /// One sweep under the shared deadline; true when it removed something.
    fn sweep(&self) -> io::Result<bool> {
        let watch = Watch::Cleanup(&self.cut);
        sweep_with(&self.ctx.run_id, |args| {
            // `rm` is asked only for what the listing showed: that has landed, however it goes.
            if args.first().is_some_and(|a| a == "rm") {
                self.found.set(true);
            }
            call(self.ctx, args, self.ctx.docker.limit, CONTROL_CAP, watch)
        })
        .map_err(Unswept::into_error)
    }
}

impl Drop for Container<'_> {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

fn owner(ctx: &Context) -> String {
    let pid = std::process::id();
    let start = procfs::read_stat(&ctx.proc_root, pid).map_or(0, |s| s.starttime);
    format!("{pid}-{start}")
}

fn mount(src: &str, dst: &str, read_only: bool) -> Vec<String> {
    let ro = if read_only { ",readonly" } else { "" };
    vec![
        "--mount".into(),
        format!("type=bind,src={src},dst={dst}{ro}"),
    ]
}

/// The container's writable mounts, each a tmpfs the scratch caps bound on its own: mount point,
/// byte limit and options. The second replaces docker's own `/dev/shm`, which no cap covers.
fn tmpfs(plan: &Plan) -> [(&'static str, u64, String); 2] {
    let caps = &plan.caps;
    let (mount, owner) = if plan.kind == PlanKind::Prepare {
        ("/tmp", "mode=1777")
    } else {
        ("/scratch", "uid=65534,gid=65534,mode=0700")
    };
    let tmpfs = |at, flags: &str, size: u64, owner: &str| {
        let files = caps.scratch_files;
        let options = format!("rw,{flags}nosuid,nodev,size={size},nr_inodes={files},{owner}");
        (at, size, options)
    };
    [
        tmpfs(mount, "", caps.scratch_bytes, owner),
        tmpfs("/dev/shm", "noexec,", caps.scratch_bytes, "mode=1777"),
    ]
}

fn pids_limit(plan: &Plan) -> i64 {
    i64::try_from(plan.caps.processes).unwrap_or(i64::MAX)
}

/// The `docker create` argv. `Run` plans get no network, read-only `/inputs` and `/deps` and a
/// `/scratch` tmpfs; `Prepare` plans get the bridge network, read-write `/deps`, read-only `/lock`
/// and a `/tmp` tmpfs. Everything else, the `/dev/shm` tmpfs included, is the same.
fn create_args(
    plan: &Plan,
    ctx: &Context,
    reference: &str,
    staged: &Path,
    user: &str,
) -> Result<Vec<String>, String> {
    let prepare = plan.kind == PlanKind::Prepare;
    let caps = &plan.caps;
    let memory = caps.memory.to_string();
    let pids = pids_limit(plan).to_string();
    let mut out = args(&["create", "--name"]);
    out.extend([
        container_name(&ctx.run_id),
        "--label".into(),
        format!("{LABEL}={}", ctx.run_id),
        "--label".into(),
        format!("blindhunk.owner={}", owner(ctx)),
    ]);
    out.extend(args(&[
        "--init",
        "--pull",
        "never",
        "--read-only",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--network",
        if prepare { "bridge" } else { "none" },
        "--user",
        user,
        "--pids-limit",
        &pids,
        "--memory",
        &memory,
        "--memory-swap",
        &memory,
        "--cpus",
        &caps.cpu_rate_in_force().to_string(),
        // What the program writes to the main process's streams must not fill the host's disk.
        "--log-driver",
        "none",
        // 1, not 0: a piped `core_pattern` ignores the limit but for 1, at which the kernel
        // writes nothing.
        "--ulimit",
        "core=1",
    ]));
    // The client adds the user's configured proxies, logins included, unless a name is given.
    for name in PROXIES {
        for name in [name.to_string(), name.to_ascii_lowercase()] {
            out.extend(["--env".into(), format!("{name}=")]);
        }
    }
    for (at, _, options) in tmpfs(plan) {
        out.extend(["--tmpfs".into(), format!("{at}:{options}")]);
    }
    let staged = mount_src(staged)?;
    out.extend(mount(
        staged,
        if prepare { "/lock" } else { "/inputs" },
        true,
    ));
    if let Some(deps) = &plan.mapping.deps {
        out.extend(mount(mount_src(deps)?, "/deps", !prepare));
    }
    out.extend(args(&[
        "--entrypoint",
        images::tools(reference).sleep,
        reference,
        "infinity",
    ]));
    Ok(out)
}

/// The names, in both cases, under which the Docker client injects its `proxies` configuration.
const PROXIES: [&str; 5] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "FTP_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
];

/// True for a `NAME=value` entry that gives a proxy variable a value.
fn proxied(entry: &Value) -> bool {
    entry
        .as_str()
        .and_then(|e| e.split_once('='))
        .is_some_and(|(name, value)| {
            !value.is_empty() && PROXIES.iter().any(|p| name.eq_ignore_ascii_case(p))
        })
}

/// Compares what docker recorded with what the run asked for: any difference means the container
/// is not the sandbox the plan relies on.
fn verify(plan: &Plan, inspect: &Value, run_id: &str, user: &str) -> Result<(), String> {
    let prepare = plan.kind == PlanKind::Prepare;
    let host = &inspect["HostConfig"];
    let empty = |v: &Value| v.is_null() || v.as_array().is_some_and(Vec::is_empty);
    let caps = &plan.caps;
    let nano_cpus = caps.cpu_rate_in_force().saturating_mul(1_000_000_000);
    let checks = [
        (host["Privileged"] == false, "the container is privileged"),
        (empty(&host["CapAdd"]), "capabilities were added"),
        (
            host["CapDrop"] == serde_json::json!(["ALL"]),
            "capabilities were not all dropped",
        ),
        (
            host["ReadonlyRootfs"] == true,
            "the root filesystem is writable",
        ),
        (
            host["NetworkMode"] == if prepare { "bridge" } else { "none" },
            "the network mode differs",
        ),
        (
            host["SecurityOpt"] == serde_json::json!(["no-new-privileges"]),
            "the security options are not exactly no-new-privileges",
        ),
        (
            ["IpcMode", "CgroupnsMode"]
                .iter()
                .all(|k| matches!(host[*k].as_str(), None | Some("" | "private"))),
            "the ipc or cgroup namespace is shared",
        ),
        (
            host["UsernsMode"].as_str().is_none_or(str::is_empty),
            "the user namespace is shared",
        ),
        (
            inspect["Config"]["User"] == user,
            "the container user differs",
        ),
        (
            inspect["Config"]["Labels"][LABEL] == run_id,
            "the run label is missing",
        ),
        (
            empty(&host["Binds"]) && empty(&host["Devices"]),
            "binds or devices were added",
        ),
        (
            host["PidMode"].as_str().is_none_or(str::is_empty),
            "the pid namespace is shared",
        ),
        // Docker reads a zero limit as none.
        (
            caps.memory > 0 && host["Memory"] == caps.memory && host["OomKillDisable"] != true,
            "the memory limit differs",
        ),
        (
            host["MemorySwap"] == caps.memory,
            "swap is not capped at the memory limit",
        ),
        (
            caps.processes > 0 && host["PidsLimit"] == pids_limit(plan),
            "the process limit differs",
        ),
        (
            nano_cpus > 0 && host["NanoCpus"] == nano_cpus,
            "the cpu rate differs",
        ),
        (
            host["Ulimits"].as_array().is_some_and(|all| {
                all.iter()
                    .any(|u| u["Name"] == "core" && u["Soft"] == 1 && u["Hard"] == 1)
            }),
            "the core limit differs",
        ),
        (
            host["LogConfig"]["Type"] == "none",
            "the container logs to the host",
        ),
        (
            !inspect["Config"]["Env"]
                .as_array()
                .is_some_and(|env| env.iter().any(proxied)),
            "a proxy setting reached the container",
        ),
    ];
    if let Some((_, what)) = checks.iter().find(|(ok, _)| !ok) {
        return Err((*what).into());
    }
    let mut want = vec![(if prepare { "/lock" } else { "/inputs" }, false)];
    if plan.mapping.deps.is_some() {
        want.push(("/deps", prepare));
    }
    want.sort_unstable();
    let mut got: Vec<(&str, bool)> = Vec::new();
    for m in inspect["Mounts"].as_array().map_or(&[][..], Vec::as_slice) {
        let dst = m["Destination"].as_str().unwrap_or("");
        got.push((dst, m["RW"] == true));
        let socket = m["Source"]
            .as_str()
            .is_some_and(|s| std::fs::metadata(s).is_ok_and(|meta| meta.file_type().is_socket()));
        if socket || m["Type"] != "bind" {
            return Err(format!("{dst} is not a plain bind mount"));
        }
    }
    got.sort_unstable();
    if got != want {
        return Err(format!("mounts are {got:?}, not {want:?}"));
    }
    let want: serde_json::Map<String, Value> = tmpfs(plan)
        .into_iter()
        .map(|(at, _, options)| (at.into(), options.into()))
        .collect();
    if caps.scratch_bytes == 0 || caps.scratch_files == 0 || host["Tmpfs"] != Value::Object(want) {
        return Err("the tmpfs mounts differ".into());
    }
    Ok(())
}

/// Limits are in milliseconds for time caps. Every cap listed is enforced by the container
/// options or the bounded reads; CPU time is not (the rate is throttled, wall time ends the run).
fn cap_records(plan: &Plan) -> Vec<CapRecord> {
    let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
    let caps = &plan.caps;
    let record = |cap, limit, status| CapRecord { cap, limit, status };
    let enforced = |cap, limit| record(cap, limit, CapStatus::Enforced);
    vec![
        enforced(Cap::WallTime, ms(caps.wall_time)),
        enforced(Cap::Stdout, caps.stdout),
        enforced(Cap::Stderr, caps.stderr),
        enforced(Cap::ScratchBytes, caps.scratch_bytes),
        enforced(Cap::ScratchFiles, caps.scratch_files),
        enforced(Cap::Memory, caps.memory),
        enforced(Cap::Processes, caps.processes),
        record(Cap::CpuTime, ms(caps.cpu_time), CapStatus::NotEnforced),
        enforced(Cap::CpuRate, caps.cpu_rate_in_force()),
        enforced(Cap::ArtifactCount, caps.artifact_count),
        enforced(Cap::ArtifactBytes, caps.artifact_bytes),
    ]
}

struct Done {
    termination: Termination,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    artifacts: Vec<Artifact>,
    refused_artifacts: Vec<Skipped>,
    skipped_inputs: Vec<Skipped>,
    work_path: PathBuf,
    check: Option<CapabilityCheck>,
    /// `on_start` was called and no container is known to be left, so `on_end` must follow.
    started: bool,
    /// What could not be removed, and why.
    leftover: Vec<String>,
}

impl Done {
    fn new(termination: Termination) -> Self {
        Self {
            termination,
            stdout: Vec::new(),
            stderr: Vec::new(),
            artifacts: Vec::new(),
            refused_artifacts: Vec::new(),
            skipped_inputs: Vec::new(),
            work_path: PathBuf::new(),
            check: None,
            started: false,
            leftover: Vec::new(),
        }
    }

    fn error(msg: impl Into<String>) -> Self {
        Self::new(Termination::Error(msg.into()))
    }

    fn refused(plan: &Plan, check: CapabilityCheck) -> Self {
        let mut done = Self::new(Termination::Refused(refusal(plan, &check)));
        done.check = Some(check);
        done
    }
}

/// Runs `plan` to the end and cleans up on every path. See the module docs: the docker CLI is
/// spawned without `setsid`.
pub(crate) fn run(plan: &Plan, ctx: &Context) -> RunResult {
    let started = Instant::now();
    // `go` writes the default CPU rate it resolved into its copy, which the records then name.
    let mut plan = plan.clone();
    let mut scratch = None;
    let mut done = go(&mut plan, ctx, &mut scratch);
    // Here, so that a return from anywhere in `go` names a scratch it leaves.
    if let Some(Err(e)) = scratch.map(|s: Scratch| s.remove()) {
        done.leftover.push(leftover(&mut done.termination, e));
    }
    let plan = &plan;
    // Scratch, container and docker clients are gone by now; only then is the run over. A container
    // that could not be removed leaves it open, so the observer's journal outlives the run.
    if done.started
        && let Some(observer) = &ctx.observer
    {
        observer.on_end();
    }
    let mut result = match done.termination {
        Termination::Refused(refusal) => RunResult::refused(ctx.run_id.clone(), plan, refusal),
        termination => RunResult {
            run_id: ctx.run_id.clone(),
            termination,
            stdout: done.stdout,
            stderr: done.stderr,
            artifacts: done.artifacts,
            refused_artifacts: done.refused_artifacts,
            skipped_inputs: done.skipped_inputs,
            work_path: done.work_path,
            duration: Duration::ZERO,
            execution: Execution {
                tier: plan.tier,
                backend: Backend::Docker,
                image: plan.mapping.image.as_ref().map(|i| i.0.clone()),
                caps: cap_records(plan),
                capability_check: None,
                containment_note: ISOLATED_NOTE.into(),
                refusals: Vec::new(),
                residual_risks: ISOLATED_RISKS.map(String::from).to_vec(),
                recovered_runs: 0,
            },
        },
    };
    result.execution.capability_check = done.check;
    for why in &done.leftover {
        note_leftover(&mut result.execution, why);
    }
    result.duration = started.elapsed();
    result
}

/// Why the plan's `docker exec` ended.
enum Stop {
    Exit(ExitStatus),
    Wall,
    Cancel,
    Cap(Cap),
    Lost(String),
}

fn go(plan: &mut Plan, ctx: &Context, kept: &mut Option<Scratch>) -> Done {
    if !valid_id(&ctx.run_id) {
        return Done::error(format!("run id {:?} is not a docker-safe name", ctx.run_id));
    }
    let prepare = plan.kind == PlanKind::Prepare;
    // The plan sees `/scratch/work` (`Run`) or its output directory `/deps` (`Prepare`).
    let (work, home) = if prepare {
        ("/deps", "/tmp")
    } else {
        ("/scratch/work", "/scratch")
    };
    if !scratch::clean_rel(&plan.cwd) {
        return Done::error("cwd leaves the work directory");
    }
    if let Some((name, _)) = plan
        .env
        .iter()
        .find(|(n, _)| n.is_empty() || n.contains('='))
    {
        return Done::error(format!("env name {name:?} is not a variable name"));
    }
    let Some(argv) = resolve_argv(&plan.argv, work) else {
        return Done::error("argv holds a path outside the work directory or tool output");
    };
    if argv.is_empty() {
        return Done::error("argv is empty");
    }
    let mut check = capability_check(plan, ctx);
    let mut daemon = None;
    // The daemon's id is for the journal, the CPU count for a rate the plan does not name.
    if check.passed && (plan.caps.cpu_rate.is_none() || ctx.observer.is_some()) {
        let info = control(ctx, &args(&["info", "--format", "{{.NCPU}} {{.ID}}"]))
            .ok()
            .map(|out| first_line(&out.stdout))
            .unwrap_or_default();
        let mut words = info.split_whitespace();
        let cpus = words.next().and_then(|n| n.parse::<u64>().ok());
        // Empty where `docker info` did not say: recovery must not take 'not listed' for gone.
        daemon = Some(words.next().unwrap_or_default().to_string());
        // Unanswered, the rate stays unnamed and is two, which docker refuses on a one-CPU host.
        if plan.caps.cpu_rate.is_none() {
            let cpus = cpus.filter(|cpus| *cpus > 0);
            plan.caps.cpu_rate = cpus.map(|cpus| cpus.min(DEFAULT_CPU_RATE));
        }
    }
    let plan: &Plan = plan;
    // Before the verdict: a cancel cuts a check short, which is no reason to refuse.
    if (ctx.cancel)() {
        return Done::new(Termination::Cancelled);
    }
    if !check.passed {
        return Done::refused(plan, check);
    }
    let Ok(reference) = image_ref(plan) else {
        return Done::error("the image vanished from the plan");
    };
    if !ctx.temp_root.is_absolute() {
        return Done::error("temp root must be an absolute path");
    }
    let scratch = &*kept.insert(
        match Scratch::create(&ctx.temp_root, Mode::ContainerReadable) {
            Ok(scratch) => scratch,
            Err(e) => {
                return Done::error(format!(
                    "cannot create scratch under {}: {e}",
                    ctx.temp_root.display()
                ));
            }
        },
    );
    let mut done = Done::new(Termination::Error(String::new()));
    done.work_path = PathBuf::from(work);
    let (user, chown) = match run_user(plan, scratch) {
        Ok(user) => user,
        Err(e) => return Done::error(e),
    };
    if chown && let Some(deps) = &plan.mapping.deps {
        // The container user is 65534 where this process is root: it must own the output dir.
        if let Err(e) = std::os::unix::fs::chown(deps, Some(65534), Some(65534)) {
            return Done::error(format!(
                "cannot hand {} to the container user: {e}",
                deps.display()
            ));
        }
    }
    let name = container_name(&ctx.run_id);
    let start = Start {
        run_id: ctx.run_id.clone(),
        tier: plan.tier,
        temp_root: ctx.temp_root.clone(),
        scratch: scratch.path().to_path_buf(),
        container: Some(name.clone()),
        label: Some(format!("{LABEL}={}", ctx.run_id)),
        daemon,
    };
    done.started = true;
    if let Some(Err(e)) = ctx.observer.as_ref().map(|o| o.on_start(&start)) {
        return Done {
            started: true,
            ..Done::error(format!("{JOURNAL_FAILED}: {e}"))
        };
    }
    done.skipped_inputs = scratch.import(&plan.inputs);
    if (ctx.cancel)() {
        done.termination = Termination::Cancelled;
        return done;
    }
    let mut container = Container {
        ctx,
        clean: false,
        cut: Cell::new(None),
        found: Cell::new(false),
    };
    let create = match create_args(plan, ctx, reference, &scratch.work(), &user) {
        Ok(create) => create,
        Err(e) => {
            return Done {
                started: true,
                ..Done::error(e)
            };
        }
    };
    // From here a container may exist, so every exit goes through `settle` and its removal check.
    let refuse = |mut done: Done, mut check: CapabilityCheck, row_name: &str, detail: String| {
        check.checks.push(row(row_name, Err(detail)));
        check.passed = false;
        let refused = Termination::Refused(refusal(plan, &check));
        done.check = Some(check);
        (done, refused)
    };
    // A client that brought no id back may have left the daemon at work: a `create` that lands
    // anyway is caught by the sweep below or, through the journal entry, at a later start.
    let id = match make(ctx, &create) {
        Ok(id) => id,
        Err((e, client)) => {
            let (done, refused) = refuse(done, check, "create", e);
            // A failed or killed create may still land in the daemon: watch the label until quiet.
            let quiet = quiesce(&container);
            let mut done = done;
            // Cut short, the create may yet land: the run is not over, so its entry stays, and
            // no further call is owed here.
            let cut_short = matches!(quiet, Ok(false));
            if cut_short {
                container.clean = true;
                done.started = false;
            }
            // Asked after the watch: a SIGTERM sent to the client too makes it end by itself.
            let may_land = client.is_some_and(|broken| broken || (ctx.cancel)());
            let mut done = settle(ctx, done, &mut container, refused);
            // Nothing seen to remove. The journal keeps the entry of a run that named no container.
            if may_land && !container.found.get() {
                done.leftover.push(format!(
                    "a failed `docker create` may still land as container {name}, \
                     and the next start removes it"
                ));
            }
            if let Err(e) = quiet {
                let why = format!("cannot remove a container the failed create left ({name}): {e}");
                if !matches!(
                    done.termination,
                    Termination::Error(_) | Termination::Cancelled
                ) {
                    let earlier = earlier(&done.termination);
                    done.termination = Termination::Error(format!("{why}{earlier}"));
                }
                done.leftover.push(why);
            }
            return done;
        }
    };
    if let Some(observer) = &ctx.observer {
        observer.on_container(&id);
    }
    let facts = control(ctx, &args(&["inspect", &id]))
        .and_then(|out| serde_json::from_slice::<Value>(&out.stdout).map_err(|e| e.to_string()))
        .and_then(|json| verify(plan, &json[0], &ctx.run_id, &user));
    match facts {
        Ok(()) => check
            .checks
            .push(row("container", Ok("isolation options verified".into()))),
        Err(e) => {
            let (done, refused) = refuse(done, check, "container", e);
            return settle(ctx, done, &mut container, refused);
        }
    }
    if let Err(e) = control(ctx, &args(&["start", &id])) {
        let (done, refused) = refuse(done, check, "start", e);
        return settle(ctx, done, &mut container, refused);
    }
    done.check = Some(check);
    // Resolved now, while the main process surely runs; judged only if the plan ends by itself.
    let pid = control(ctx, &args(&["inspect", "--format", "{{.State.Pid}}", &id]))
        .map(|out| first_line(&out.stdout))
        .map_err(|e| format!("isolated cap attribution failed: docker inspect: {e}"));
    let cgroup = pid
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|pid| attrib::cgroup_dir(&ctx.proc_root, &ctx.cgroup_root, pid, &id));
    let exec_prefix = |workdir: &str| args(&["exec", "--user", &user, "--workdir", workdir, &name]);
    let tools = images::tools(reference);

    let mut dirs: Vec<String> = XDG.iter().map(|d| format!("{home}/xdg/{d}")).collect();
    dirs.extend(["home", "tmp"].map(|d| format!("{home}/{d}")));
    let cwd = plan.cwd.to_string_lossy();
    let workdir = if cwd.is_empty() {
        work.to_string()
    } else {
        format!("{work}/{cwd}")
    };
    dirs.push(workdir.clone());
    let mut mkdir = exec_prefix("/");
    mkdir.push(MKDIR.into());
    mkdir.push("-p".into());
    mkdir.extend(dirs);
    if let Err(e) = control(ctx, &mkdir) {
        let message = format!("cannot prepare the container: {e}");
        return settle(ctx, done, &mut container, Termination::Error(message));
    }
    if !prepare {
        let mut copy = exec_prefix("/");
        copy.extend(args(&[CP, "-R", "/inputs/.", work]));
        if let Err(e) = control(ctx, &copy) {
            let message = format!("cannot copy the inputs: {e}");
            return settle(ctx, done, &mut container, Termination::Error(message));
        }
    }

    let mut exec_args = exec_prefix(&workdir);
    exec_args.extend([tools.env.into(), "-i".into()]);
    exec_args.extend(
        child_env(&plan.env, Path::new(home))
            .into_iter()
            .map(|(k, v)| format!("{k}={v}")),
    );
    exec_args.extend(argv);
    let mut exec = match spawn(ctx, &exec_args) {
        Ok(child) => Proc(child),
        Err(e) => {
            done.termination = Termination::Error(format!("cannot start docker exec: {e}"));
            return finish(done, &mut container);
        }
    };
    let (out, err) = match pipes(&mut exec.0, plan.caps.stdout, plan.caps.stderr) {
        Ok(pair) => pair,
        Err(e) => {
            done.termination = Termination::Error(format!("cannot read docker exec: {e}"));
            return finish(done, &mut container);
        }
    };
    let begun = Instant::now();
    let (mut last_poll, mut tick) = (begun, 0u64);
    let stop = loop {
        match exec.0.try_wait() {
            Ok(Some(status)) => break Stop::Exit(status),
            Ok(None) => {}
            Err(e) => break Stop::Lost(e.to_string()),
        }
        if (ctx.cancel)() {
            break Stop::Cancel;
        }
        if begun.elapsed() >= plan.caps.wall_time {
            break Stop::Wall;
        }
        if out.exceeded() {
            break Stop::Cap(Cap::Stdout);
        }
        if err.exceeded() {
            break Stop::Cap(Cap::Stderr);
        }
        if last_poll.elapsed() >= POLL {
            tick += 1;
            last_poll = Instant::now();
            if let Some(observer) = &ctx.observer {
                observer.on_poll(tick);
            }
        }
        std::thread::sleep(SLICE);
    };
    if !matches!(stop, Stop::Exit(_)) {
        container.cut.set(Some(cleanup_end(ctx)));
        // Removing the container kills everything in it at once, whatever it ignores.
        let _ = container.remove();
    }
    drop(exec);
    let (out_over, err_over);
    let (out_whole, err_whole);
    (
        (done.stdout, out_over, out_whole),
        (done.stderr, err_over, err_whole),
    ) = gather(ctx, out, err, Watch::Cleanup(&container.cut), true);
    let exited = matches!(stop, Stop::Exit(_));
    done.termination = match stop {
        Stop::Exit(_) if (ctx.cancel)() => Termination::Cancelled,
        Stop::Exit(status) => match (status.code(), status.signal()) {
            (Some(code), _) => Termination::Exited(code),
            (None, Some(signal)) => Termination::Signaled(signal),
            (None, None) => Termination::Error("docker exec ended without a status".into()),
        },
        Stop::Wall => Termination::Timeout,
        Stop::Cancel => Termination::Cancelled,
        Stop::Cap(cap) => Termination::CapExceeded(cap),
        Stop::Lost(e) => Termination::Error(format!("cannot wait for docker exec: {e}")),
    };
    if matches!(
        done.termination,
        Termination::Exited(_) | Termination::Signaled(_)
    ) {
        // A burst of output can end the plan before the loop sees the overflow.
        let end = Instant::now() + ATTRIB_LIMIT;
        let left = || end.saturating_duration_since(Instant::now());
        let verdict = if out_over {
            Attribution::Exceeded(Cap::Stdout)
        } else if err_over {
            Attribution::Exceeded(Cap::Stderr)
        } else {
            let mounts = tmpfs(plan).map(|(at, size, _)| (at, size));
            let df = |flag: &str| {
                let mut df = args(&["exec", "--user", READER, &name, tools.df, flag]);
                df.extend(mounts.map(|(at, _)| at.to_string()));
                match call(ctx, &df, left(), ERR_CAP, Watch::Cancel) {
                    Ok(out) if out.code == Some(0) && !out.truncated => Ok(out.stdout),
                    Ok(out) => Err(describe(&out)),
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => Err(format!(
                        "the df calls ran past their shared {} s",
                        ATTRIB_LIMIT.as_secs()
                    )),
                    Err(e) => Err(e.to_string()),
                }
            };
            let cgroup = cgroup.as_deref().map_err(String::as_str);
            let output = [&done.stdout[..], &done.stderr[..]];
            attrib::attribute(cgroup, df, &mounts, plan.caps.scratch_files, output)
        };
        match verdict {
            Attribution::Clear => {}
            Attribution::Exceeded(cap) => done.termination = Termination::CapExceeded(cap),
            Attribution::Unobservable(why) => {
                // Only a container that was seen running can be said to have stopped.
                let gone = cgroup.is_ok() && pid.is_ok_and(|pid| stopped(&ctx.proc_root, &pid));
                done.termination = Termination::BudgetUnobservable(if gone {
                    "the container stopped before its caps could be read".into()
                } else {
                    why
                });
            }
        }
    }
    // Output that was not read whole cannot support a pass.
    if !(out_whole && err_whole)
        && matches!(
            done.termination,
            Termination::Exited(_) | Termination::Signaled(_)
        )
    {
        done.termination = Termination::BudgetUnobservable(CUT.into());
    }
    if matches!(done.termination, Termination::Exited(_)) {
        let end = Instant::now() + CONTROL_LIMIT;
        (done.artifacts, done.refused_artifacts) = collect(plan, ctx, &name, &user, work, end);
        // As at trusted-local: the first cap hit ends the run, with no partial artifacts.
        let capped = done.refused_artifacts.iter();
        if let Some(cap) = capped.filter_map(|s| over(&s.reason)).next() {
            done.termination = Termination::CapExceeded(cap);
            done.artifacts.clear();
        }
    }
    // A cancel that arrived while the run was judged or collected wins.
    if exited && (ctx.cancel)() {
        done.termination = Termination::Cancelled;
    }
    // A cap or an unreadable budget found only now starts the same deadline as a stopped plan.
    if matches!(
        done.termination,
        Termination::CapExceeded(_) | Termination::BudgetUnobservable(_)
    ) && container.cut.get().is_none()
    {
        container.cut.set(Some(cleanup_end(ctx)));
    }
    finish(done, &mut container)
}

/// Whether the container's main process has exited. Asked of the kernel: the container's cgroup
/// goes before docker records the stop. A `/proc` that cannot show this process says nothing.
fn stopped(proc_root: &Path, pid: &str) -> bool {
    let stat = |pid| procfs::read_stat(proc_root, pid);
    stat(std::process::id()).is_some()
        && pid.parse().is_ok_and(|pid| {
            procfs::record(proc_root, pid)
                .is_ok_and(|s| s.is_none_or(|s| matches!(s.state, 'Z' | 'X')))
        })
}

/// Ends a run that stopped during setup: a requested cancellation wins over whatever the
/// interrupted call reported, and the container is removed.
fn settle(
    ctx: &Context,
    mut done: Done,
    container: &mut Container,
    termination: Termination,
) -> Done {
    done.termination = if (ctx.cancel)() {
        Termination::Cancelled
    } else {
        termination
    };
    finish(done, container)
}

/// Removes the container. A failed removal is told beside the ending of a run that a cancel, the
/// wall time, a cap or an unmeasured cap stopped; any other ending becomes the error: a container
/// left behind is never a clean run, and a refusal that left one is not just a refusal.
fn finish(mut done: Done, container: &mut Container) -> Done {
    if let Err(e) = container.remove() {
        let name = container_name(&container.ctx.run_id);
        let why = format!("cannot remove the container {name}: {e}");
        if !matches!(
            done.termination,
            Termination::Timeout
                | Termination::Cancelled
                | Termination::CapExceeded(_)
                | Termination::BudgetUnobservable(_)
        ) {
            let earlier = earlier(&done.termination);
            done.termination = Termination::Error(format!("{why}{earlier}"));
        }
        // It may still be there, so the run is not over: its entry stays for recovery.
        done.leftover.push(why);
        done.started = false;
    }
    done
}

/// What had already gone wrong, to stay beside the cleanup error that takes its place.
fn earlier(termination: &Termination) -> String {
    match termination {
        Termination::Refused(r) => format!("; the run was refused: {}", r.diagnostics.join("; ")),
        Termination::Error(cause) => format!("; the run had failed: {cause}"),
        _ => String::new(),
    }
}

/// The container user: nobody, except a `Prepare` plan, which runs as the invoking user so the
/// files it writes to the output directory belong to that user (root maps to nobody).
fn run_user(plan: &Plan, scratch: &Scratch) -> Result<(String, bool), String> {
    if plan.kind == PlanKind::Run {
        return Ok((NOBODY.into(), false));
    }
    // A directory this process just created belongs to its effective user and group.
    let meta =
        std::fs::metadata(scratch.path()).map_err(|e| format!("cannot stat scratch: {e}"))?;
    Ok(match meta.uid() {
        0 => (NOBODY.into(), true),
        uid => (format!("{uid}:{}", meta.gid()), false),
    })
}

/// The verdict on one requested path.
enum Judged {
    Absent,
    Refused(String),
    File(Vec<u8>),
}

fn item_name(item: &tar::Item) -> &str {
    let (tar::Item::File { name, .. } | tar::Item::Dir { name } | tar::Item::Rejected { name, .. }) =
        item;
    name
}

/// Judges the archive of one path (`chain`: the path and each of its parents). Every parent must
/// be a directory entry: a symlink anywhere on the path shows up as a refused entry and refuses the
/// file, and nothing is read through one. An entry that is not on the chain is returned as a
/// recorded refusal, never dropped.
fn judge(chain: &[String], items: Vec<tar::Item>) -> (Judged, Vec<Skipped>) {
    let mut unmatched = Vec::new();
    let mut by_name: HashMap<String, tar::Item> = HashMap::new();
    for item in items {
        let name = item_name(&item).to_string();
        if chain.contains(&name) {
            by_name.entry(name).or_insert(item);
        } else {
            let why = match &item {
                tar::Item::Rejected { reason, .. } => reason.as_str(),
                _ => "not requested",
            };
            unmatched.push(Skipped {
                rel: PathBuf::from(&name),
                reason: format!("unexpected archive entry: {why}"),
            });
        }
    }
    let Some((last, parents)) = chain.split_last() else {
        return (Judged::Absent, unmatched);
    };
    for parent in parents {
        match by_name.get(parent) {
            Some(tar::Item::Dir { .. }) => {}
            // An oversize parent is a file, not the artifact: no cap hit.
            Some(tar::Item::Rejected { reason, .. }) if reason != tar::OVER_BYTES => {
                return (Judged::Refused(reason.clone()), unmatched);
            }
            Some(_) => {
                let why = "path crosses a non-directory or symlink";
                return (Judged::Refused(why.into()), unmatched);
            }
            None => return (Judged::Absent, unmatched),
        }
    }
    let judged = match by_name.remove(last) {
        None => Judged::Absent,
        Some(tar::Item::Rejected { reason, .. }) => Judged::Refused(reason),
        Some(tar::Item::Dir { .. }) => Judged::Refused("not a regular file".into()),
        Some(tar::Item::File { data, .. }) => Judged::File(data),
    };
    (judged, unmatched)
}

/// `tar --no-recursion` over one path and all of its parents, read back as entries. A failure is
/// the reason to refuse that one path; other artifacts are archived on their own.
fn archive(
    plan: &Plan,
    ctx: &Context,
    container: &str,
    user: &str,
    work: &str,
    chain: &[String],
    limit: Duration,
) -> Result<Vec<tar::Item>, String> {
    let tools = images::tools(plan.mapping.image.as_ref().map_or("", |i| i.0.as_str()));
    let mut tar = args(&["exec", "--user", user, container, tools.tar]);
    tar.extend(args(&["-C", work, "--no-recursion", "-cf", "-"]));
    tar.extend(chain.iter().map(|n| format!("./{n}")));
    let max = plan.caps.artifact_bytes;
    // Room for the padding and every header of an archive whose artifact is within the cap.
    let headers: u64 = chain.iter().map(|n| 2048 + n.len() as u64).sum();
    let cap = max.saturating_add(2 * RECORD + headers);
    // tar exits 1 or 2 for a path that is not there; the other entries are still archived.
    let out = match call(ctx, &tar, limit, cap, Watch::Cancel) {
        Ok(out) if out.truncated || out.code.is_some_and(|c| c <= 2) => out,
        Ok(out) => return Err(format!("collection failed: {}", describe(&out))),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => return Err(NOT_IN_TIME.into()),
        Err(e) => return Err(format!("collection failed: {e}")),
    };
    let items = tar::read_entries(out.stdout.as_slice(), max)
        .map_err(|e| format!("collection failed: {e}"))?;
    // Only an entry over the cap explains a cut; `judge` calls it a breach only for the artifact
    // itself.
    let over = matches!(items.last(), Some(tar::Item::Rejected { reason, .. }) if reason == tar::OVER_BYTES);
    if out.truncated && !over {
        return Err("collection failed: the archive was cut".into());
    }
    Ok(items)
}

/// The artifact cap a refusal reason stands for.
fn over(reason: &str) -> Option<Cap> {
    match reason {
        tar::OVER_BYTES => Some(Cap::ArtifactBytes),
        tar::OVER_COUNT => Some(Cap::ArtifactCount),
        _ => None,
    }
}

/// Collects the named files from the container, each from its own archive, so one broken artifact
/// refuses only itself. The first artifact cap ends collection. Every path not collected by then,
/// by `end`, or after a cancel, is listed as refused.
fn collect(
    plan: &Plan,
    ctx: &Context,
    container: &str,
    user: &str,
    work: &str,
    end: Instant,
) -> (Vec<Artifact>, Vec<Skipped>) {
    let (mut artifacts, mut refused) = (Vec::new(), Vec::new());
    let mut total = 0u64;
    let mut rest = plan.artifacts.iter();
    for rel in rest.by_ref() {
        let mut refuse = |reason: &str| {
            refused.push(Skipped {
                rel: rel.clone(),
                reason: reason.into(),
            });
        };
        if !scratch::clean_rel(rel) || rel.as_os_str().is_empty() {
            refuse("path leaves the work directory");
            continue;
        }
        let parts: Option<Vec<&str>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
        let Some(parts) = parts else {
            refuse("path is not UTF-8");
            continue;
        };
        let chain: Vec<String> = (1..=parts.len()).map(|n| parts[..n].join("/")).collect();
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            refuse(NOT_IN_TIME);
            continue;
        }
        if (ctx.cancel)() {
            refuse("collection cancelled");
            continue;
        }
        let items = match archive(plan, ctx, container, user, work, &chain, left) {
            Ok(items) => items,
            Err(reason) => {
                refuse(&reason);
                continue;
            }
        };
        let (judged, unmatched) = judge(&chain, items);
        match judged {
            Judged::Absent => {}
            Judged::Refused(reason) => refuse(&reason),
            Judged::File(_) if artifacts.len() as u64 >= plan.caps.artifact_count => {
                refuse(tar::OVER_COUNT);
            }
            Judged::File(ref data) if total + data.len() as u64 > plan.caps.artifact_bytes => {
                refuse(tar::OVER_BYTES);
            }
            Judged::File(bytes) => {
                total += bytes.len() as u64;
                artifacts.push(Artifact {
                    rel: rel.clone(),
                    bytes,
                });
            }
        }
        refused.extend(unmatched);
        if refused.iter().any(|s| over(&s.reason).is_some()) {
            break;
        }
    }
    refused.extend(rest.map(|rel| Skipped {
        rel: rel.clone(),
        reason: AFTER_CAP.into(),
    }));
    (artifacts, refused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Arg, DockerCli};
    use std::process::Command;
    use std::sync::Arc;

    const CASE: &str = "BH_OCI_CASE";

    /// Runs `name` again in a child test process: the spawn log path is set only there.
    fn reexec(name: &str, log: &Path, fake: &Path) -> String {
        let home = tempfile::tempdir().unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture"])
            .env(CASE, fake)
            .env("BLINDHUNK_TEST_SPAWN_LOG", log)
            .env("HOME", home.path())
            .env("BLINDHUNK_HOME", home.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
        text
    }

    #[test]
    fn redact_url_follows_the_store_rule() {
        for (input, want) in [
            ("https://h/p?q=a@b", "https://h/p?q=a@b"),
            ("https://u@h", "https://[REDACTED]@h"),
            (
                "a https://x:y@h1/p b ssh://z@h2",
                "a https://[REDACTED]@h1/p b ssh://[REDACTED]@h2",
            ),
            ("no url here", "no url here"),
            ("https://h see a@b", "https://h see a@b"),
            ("--url=https://u:p@ss@h/x", "--url=https://[REDACTED]@h/x"),
            ("https://u:p@ss@h", "https://[REDACTED]@h"),
            ("https://u:p@h tail", "https://[REDACTED]@h tail"),
            ("--url=https://u:p@h/x", "--url=https://[REDACTED]@h/x"),
            ("https://u:p@h", "https://[REDACTED]@h"),
            (
                "https://a.example,https://userB:pwB@h2",
                "https://a.example,https://[REDACTED]@h2",
            ),
            (
                "https://q.example?u=https://userQ:pwQ@h3",
                "https://q.example?u=https://[REDACTED]@h3",
            ),
            (
                "https://https://userE:pwE@h6",
                "https://https://[REDACTED]@h6",
            ),
            (
                "https://u:p@h1,https://v:q@h2",
                "https://[REDACTED]@h1,https://[REDACTED]@h2",
            ),
        ] {
            assert_eq!(redact_url(input), want, "{input}");
        }
    }

    /// Docker's own text loses its logins before it is cut, quoted or printed.
    #[test]
    fn logins_in_docker_messages_never_reach_a_person() {
        const NAME: &str = "oci::tests::logins_in_docker_messages_never_reach_a_person";
        if let Some(fake) = std::env::var_os(CASE) {
            let temp = tempfile::tempdir().unwrap();
            let ctx = Context {
                docker: DockerCli {
                    program: fake.into(),
                    env: Vec::new(),
                    limit: CONTROL_LIMIT,
                },
                temp_root: temp.path().into(),
                ..Context::default()
            };
            println!("{:?}", crate::execute(&sample_plan(false), &ctx));
            return;
        }
        // The first line is cut inside the password, past which the `@` is.
        let password = "SECRET".repeat(7);
        for leftover in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let listed = if leftover { "fail" } else { "true" };
            let body = format!(
                "fail() {{ echo \"$(printf '%0170d' 0) https://user:{password}@registry/x\" >&2; exit 1; }}\n\
                 case \"$1\" in\n\
                 version) echo 29.0.0;; image) echo sha256:ab;; info) echo 8;;\n\
                 ps) {listed};; *) fail;; esac\n"
            );
            let fake = fake_docker(dir.path(), &body);
            let text = reexec(NAME, &dir.path().join("spawn.log"), &fake);
            assert!(!text.contains("SECRET"), "{text}");
            assert!(text.contains("https://[REDACTED]@registry/x"), "{text}");
            assert_eq!(text.contains("warning: left behind"), leftover, "{text}");
        }
    }

    fn fake_docker(dir: &Path, body: &str) -> PathBuf {
        let (draft, fake) = (dir.join("docker.draft"), dir.join("docker"));
        std::fs::write(&draft, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&draft, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        // `cp` writes the file that runs: a write descriptor held here would be inherited by
        // another test's fork and make the script "Text file busy".
        let copy = Command::new("cp").arg("-p").args([&draft, &fake]).status();
        assert!(copy.unwrap().success());
        fake
    }

    #[test]
    fn cancel_interrupts_a_pull() {
        let tmp = tempfile::tempdir().unwrap();
        let started = tmp.path().join("started");
        let body = format!(": > {}\nexec sleep 20", started.display());
        let ctx = Context {
            docker: DockerCli {
                program: fake_docker(tmp.path(), &body),
                env: Vec::new(),
                limit: CONTROL_LIMIT,
            },
            cancel: Arc::new(move || started.exists()),
            ..Context::default()
        };
        let began = Instant::now();
        let ended = pull(&ctx, &images::BUSYBOX).map_err(|e| e.kind());
        assert_eq!(ended, Err(io::ErrorKind::Interrupted));
        assert!(began.elapsed() < Duration::from_secs(10));
    }

    /// Every docker call goes through `docker` and appends one `tool:docker <argv>` line.
    #[test]
    fn spawn_log_records_tool_docker_argv() {
        if let Some(fake) = std::env::var_os(CASE) {
            let ctx = Context {
                docker: DockerCli {
                    program: fake.into(),
                    env: Vec::new(),
                    limit: CONTROL_LIMIT,
                },
                ..Context::default()
            };
            let out = docker(&ctx, &["version", "--format", "{{.Server.Version}}"]).unwrap();
            assert_eq!((out.code, out.stdout), (Some(0), b"29.0.0\n".to_vec()));
            docker(&ctx, &["ps", "-aq"]).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let fake = fake_docker(dir.path(), "echo 29.0.0\n");
        let log = dir.path().join("spawn.log");
        reexec(
            "oci::tests::spawn_log_records_tool_docker_argv",
            &log,
            &fake,
        );
        let program = fake.display();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap_or_default(),
            format!(
                "tool:docker {program} version --format {{{{.Server.Version}}}}\ntool:docker {program} ps -aq\n"
            )
        );
    }

    /// DEC-049 item 12: `DockerCli::limit` ends a hung call, and a limit the clock cannot hold is
    /// replaced by 30 s, which the message then names.
    #[test]
    fn every_docker_call_ends_at_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = Context::default();
        let body = "[ \"$1\" = now ] && exit\nexec sleep 40\n";
        ctx.docker.program = fake_docker(dir.path(), body);
        ctx.docker.limit = Duration::from_secs(1);
        let said = |e: io::Error| e.to_string();
        let asked = docker(&ctx, &["a"]).err().map(said);
        assert_eq!(asked.as_deref(), Some("docker a ran past 1 s"));
        let set_up = control(&ctx, &args(&["b"])).err();
        assert_eq!(set_up.as_deref(), Some("docker b ran past 1 s"));
        let swept = sweep(&ctx, "x", Watch::Cleanup(&Cell::new(None)));
        let swept = swept.map_err(Unswept::into_error).err().map(said);
        assert_eq!(swept.as_deref(), Some("docker ps ran past 1 s"));
        ctx.docker.limit = Duration::MAX;
        assert_eq!(docker(&ctx, &["now"]).unwrap().code, Some(0));
        let hung = control(&ctx, &args(&["c"])).err();
        assert_eq!(hung.as_deref(), Some("docker c ran past 30 s"));
        ctx.cancel_cleanup = Duration::MAX;
        let ahead = cleanup_end(&ctx) - Instant::now();
        assert!((29..=30).contains(&ahead.as_secs()), "{ahead:?}");
    }

    /// Only the run's own output cap starts the cleanup deadline, not that of a `ps` or an `rm`.
    #[test]
    fn a_cleanup_call_past_its_cap_starts_no_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = Context::default();
        // The process left behind keeps the pipes open, so the call waits for them.
        let body = format!(
            "head -c 70000 /dev/zero >&2\nwhile [ -d '{}' ]; do sleep 0.1; done &\n",
            dir.path().display()
        );
        ctx.docker.program = fake_docker(dir.path(), &body);
        let cut = Cell::new(None);
        let watch = Watch::Cleanup(&cut);
        let out = call(&ctx, &args(&["ps"]), CONTROL_LIMIT, CONTROL_CAP, watch).unwrap();
        assert!(!out.complete, "the pipes were not held");
        assert_eq!(cut.get(), None);
    }

    #[test]
    fn a_setup_call_cut_at_its_cap_names_the_setup_call() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = Context::default();
        ctx.docker.program = fake_docker(dir.path(), "head -c 5000000 /dev/zero\n");
        let why = control(&ctx, &args(&["inspect"])).err().unwrap();
        assert_eq!(
            why,
            "the setup call `docker inspect` printed more than 4 MiB"
        );
    }

    /// DEC-044: a terminal's Ctrl-C reaches only BlindHunk, and a client never outlives it.
    #[test]
    fn docker_clients_leave_the_terminal_group_and_die_with_their_parent() {
        const ORPHAN: &str = "BH_ORPHAN_CASE";
        let name = "oci::tests::docker_clients_leave_the_terminal_group_and_die_with_their_parent";
        if let Some(fake) = std::env::var_os(ORPHAN) {
            let mut ctx = Context::default();
            ctx.docker.program = fake.into();
            let _ = docker(&ctx, &["hang"]);
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let fake = fake_docker(
            dir.path(),
            &format!(
                "[ \"$1\" = hang ] && {{ echo $$ > '{}'; exec sleep 20; }}\ncut -d' ' -f5 /proc/$$/stat\n",
                pid.display()
            ),
        );
        let mut ctx = Context::default();
        ctx.docker.program = fake.clone();
        let group = first_line(&docker(&ctx, &["group"]).unwrap().stdout);
        // SAFETY: no arguments and no failure mode.
        let own = unsafe { libc::getpgrp() }.to_string();
        assert!(!group.is_empty() && group != own, "{group} {own}");

        let mut parent = Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact"])
            .env(ORPHAN, &fake)
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        let client: u32 = loop {
            let text = std::fs::read_to_string(&pid).unwrap_or_default();
            if let Ok(pid) = text.trim().parse() {
                break pid;
            }
            assert!(Instant::now() < end, "the client never started");
            std::thread::sleep(SLICE);
        };
        parent.kill().unwrap();
        parent.wait().unwrap();
        let alive =
            || procfs::read_stat(Path::new("/proc"), client).is_some_and(|s| s.state != 'Z');
        let end = Instant::now() + Duration::from_secs(5);
        while alive() && Instant::now() < end {
            std::thread::sleep(SLICE);
        }
        assert!(!alive(), "the client outlived its parent");
    }

    /// A call past its limit is killed and reaped, and the control env is exactly the injected one.
    #[test]
    fn docker_calls_are_limited_and_run_with_only_the_injected_env() {
        let dir = tempfile::tempdir().unwrap();
        let fake = fake_docker(dir.path(), "env\n");
        let mut ctx = Context {
            docker: DockerCli {
                program: fake,
                env: vec![("DOCKER_CONTEXT".into(), "mine".into())],
                limit: CONTROL_LIMIT,
            },
            ..Context::default()
        };
        ctx.parent_env.push(("GITHUB_TOKEN".into(), "t".into()));
        let out = docker(&ctx, &["x"]).unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("DOCKER_CONTEXT=mine") && !text.contains("GITHUB_TOKEN"),
            "{text}"
        );
        // The call past its limit is an error and its process is killed and reaped.
        let pid = dir.path().join("pid");
        let slow = fake_docker(
            dir.path(),
            &format!("echo $$ > {}\nexec sleep 30\n", pid.display()),
        );
        ctx.docker.program = slow;
        let err = call(
            &ctx,
            &args(&["x"]),
            Duration::from_millis(300),
            CONTROL_CAP,
            Watch::Cancel,
        )
        .err()
        .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let pid = std::fs::read_to_string(&pid).unwrap();
        assert!(
            !Path::new("/proc").join(pid.trim()).exists(),
            "the timed-out docker call was left running"
        );
        let loud = fake_docker(dir.path(), "head -c 100000 /dev/zero\n");
        ctx.docker.program = loud;
        let out = call(&ctx, &args(&["x"]), CONTROL_LIMIT, 1000, Watch::Cancel).unwrap();
        assert_eq!((out.stdout.len(), out.truncated), (1000, true));
    }

    #[test]
    fn pulls_take_digests_only_and_ids_are_docker_safe() {
        let unpinned = Image {
            reference: "docker.io/library/busybox:latest",
            ..images::BUSYBOX
        };
        let err = pull(&Context::default(), &unpinned).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        for bad in ["", "-x", "a b", "a/b", "a=b", &"x".repeat(65)] {
            assert!(!valid_id(bad), "{bad:?}");
        }
        assert!(valid_id("run-0123abcd.x_y"));
    }

    #[test]
    fn remove_by_label_rejects_unsafe_run_ids_before_any_call() {
        let ctx = Context {
            docker: DockerCli {
                program: "/nonexistent/docker".into(),
                env: Vec::new(),
                limit: CONTROL_LIMIT,
            },
            ..Context::default()
        };
        for bad in ["", "a b", "x,y=z", "-r", "a=b", "run\nx"] {
            let err = remove_by_label(&ctx, bad).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
    }

    /// One deadline covers the whole collection, and what it cuts off is listed.
    #[test]
    fn artifacts_share_one_collection_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let fake = fake_docker(
            dir.path(),
            &format!("echo call >> '{}'\nexec sleep 3\n", calls.display()),
        );
        let ctx = Context {
            docker: DockerCli {
                program: fake,
                env: vec![("PATH".into(), "/usr/bin:/bin".into())],
                limit: CONTROL_LIMIT,
            },
            ..Context::default()
        };
        let mut plan = sample_plan(false);
        plan.artifacts = ["a", "b", "c"].map(PathBuf::from).to_vec();
        let end = Instant::now() + Duration::from_millis(500);
        let (artifacts, refused) = collect(&plan, &ctx, "c", NOBODY, "/scratch/work", end);
        let refused: Vec<(&str, &str)> = refused
            .iter()
            .map(|s| (s.rel.to_str().unwrap(), s.reason.as_str()))
            .collect();
        assert!(artifacts.is_empty());
        assert_eq!(refused, ["a", "b", "c"].map(|rel| (rel, NOT_IN_TIME)));
        assert_eq!(std::fs::read_to_string(calls).unwrap(), "call\n");
    }

    fn sample_plan(deps: bool) -> Plan {
        use crate::plan::{Caps, ImageRef, RunnerMapping, Tier};
        Plan {
            kind: PlanKind::Run,
            tier: Tier::Isolated,
            mapping: RunnerMapping {
                id: "x".into(),
                program: "/bin/sh".into(),
                image: Some(ImageRef(images::BUSYBOX.reference.into())),
                deps: deps.then(|| "/deps".into()),
                remedy: "r".into(),
            },
            argv: vec![Arg::Lit("/bin/sh".into())],
            cwd: PathBuf::new(),
            inputs: Vec::new(),
            env: Vec::new(),
            caps: Caps::default(),
            artifacts: Vec::new(),
            untrusted_candidate: false,
        }
    }

    /// A record that cannot be read shows nothing: the container may well be running.
    #[test]
    fn an_unreadable_record_does_not_show_a_container_as_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let own = std::process::id().to_string();
        std::os::unix::fs::symlink(format!("/proc/{own}"), dir.path().join(own)).unwrap();
        std::fs::create_dir(dir.path().join("4000000")).unwrap();
        std::fs::write(dir.path().join("4000000/stat"), "no record").unwrap();
        assert!(!stopped(dir.path(), "4000000"));
        // No such process is what a stopped one looks like.
        assert!(stopped(dir.path(), "4000001"));
    }

    #[test]
    fn an_early_return_names_the_scratch_it_leaves() {
        use crate::outcome::RunObserver;
        use std::os::unix::fs::PermissionsExt;
        /// Makes the scratch impossible to remove, then fails the start.
        struct Stuck;
        impl RunObserver for Stuck {
            fn on_start(&self, start: &Start) -> io::Result<()> {
                std::fs::set_permissions(&start.temp_root, PermissionsExt::from_mode(0o500))?;
                let daemon = &start.daemon;
                Err(io::Error::other(format!("no journal, daemon {daemon:?}")))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("temp");
        std::fs::create_dir(&temp).unwrap();
        let body = "case \"$1\" in version) echo 29.0.0;; image) echo sha256:ab;; \
                    info) echo 8;; *) exit 1;; esac\n";
        let ctx = Context {
            docker: DockerCli {
                program: fake_docker(dir.path(), body),
                env: Vec::new(),
                limit: CONTROL_LIMIT,
            },
            temp_root: temp.clone(),
            observer: Some(Arc::new(Stuck)),
            ..Context::default()
        };
        let r = crate::execute(&sample_plan(false), &ctx);
        std::fs::set_permissions(&temp, PermissionsExt::from_mode(0o700)).unwrap();
        // A daemon that did not say who it is is recorded as unknown, not as none.
        let why = format!("{:?}", r.termination);
        assert!(why.contains(r#"daemon Some(\"\")"#), "{why}");
        let risks = &r.execution.residual_risks;
        assert!(
            risks.iter().any(|risk| risk.starts_with("left behind: ")),
            "run this test as an ordinary user: {:?} {risks:?}",
            r.termination
        );
    }

    fn good_inspect() -> Value {
        serde_json::json!({
            "Config": {"User": NOBODY, "Labels": {"blindhunk.run": "r1"},
                "Env": ["PATH=/usr/bin", "HTTP_PROXY=", "no_proxy="]},
            "HostConfig": {
                "Privileged": false, "CapAdd": null, "CapDrop": ["ALL"], "ReadonlyRootfs": true,
                "NetworkMode": "none", "SecurityOpt": ["no-new-privileges"], "Binds": null,
                "Devices": null, "PidMode": "", "IpcMode": "private", "UsernsMode": "",
                "CgroupnsMode": "private", "Memory": 2147483648u64,
                "MemorySwap": 2147483648u64, "PidsLimit": 256, "NanoCpus": 2000000000u64,
                "OomKillDisable": null, "LogConfig": {"Type": "none", "Config": {}},
                "Ulimits": [{"Name": "core", "Soft": 1, "Hard": 1}],
                "Tmpfs": {
                    "/scratch": "rw,nosuid,nodev,size=268435456,nr_inodes=10000,uid=65534,gid=65534,mode=0700",
                    "/dev/shm": "rw,noexec,nosuid,nodev,size=268435456,nr_inodes=10000,mode=1777"
                }
            },
            "Mounts": [{"Type": "bind", "Source": "/nonexistent/x", "Destination": "/inputs", "RW": false}]
        })
    }

    /// The verified container is exactly the sandbox asked for: each comparison refuses its own
    /// weakening, for the reason it names.
    #[test]
    fn verify_accepts_the_sandbox_and_refuses_each_weakening() {
        use serde_json::json;
        use std::os::unix::net::UnixListener;
        let refused = |plan: &Plan, good: &Value, pointer: &str, value: Value, why: &str| {
            let mut inspect = good.clone();
            *inspect.pointer_mut(pointer).unwrap() = value.clone();
            let got = verify(plan, &inspect, "r1", NOBODY);
            assert_eq!(got, Err(why.to_string()), "{pointer} {value}");
        };
        let bind = |source: &str, at: &str, rw: bool| json!({"Type": "bind", "Source": source, "Destination": at, "RW": rw});
        let inputs = bind("/nonexistent/x", "/inputs", false);
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();

        let plan = sample_plan(false);
        let good = good_inspect();
        verify(&plan, &good, "r1", NOBODY).unwrap();
        let privileged = "the container is privileged";
        let dropped = "capabilities were not all dropped";
        let security = "the security options are not exactly no-new-privileges";
        let shared = "the ipc or cgroup namespace is shared";
        let added = "binds or devices were added";
        let core = "the core limit differs";
        let tmpfs_differs = "the tmpfs mounts differ";
        let plain = "/inputs is not a plain bind mount";
        let want = r#"not [("/inputs", false)]"#;
        for (pointer, value, why) in [
            ("/HostConfig/Privileged", json!(true), privileged),
            (
                "/HostConfig/CapAdd",
                json!(["SYS_ADMIN"]),
                "capabilities were added",
            ),
            ("/HostConfig/CapDrop", json!(null), dropped),
            ("/HostConfig/CapDrop", json!(["NET_RAW"]), dropped),
            (
                "/HostConfig/ReadonlyRootfs",
                json!(false),
                "the root filesystem is writable",
            ),
            (
                "/HostConfig/NetworkMode",
                json!("bridge"),
                "the network mode differs",
            ),
            (
                "/HostConfig/SecurityOpt",
                json!(["no-new-privileges", "seccomp=unconfined"]),
                security,
            ),
            (
                "/HostConfig/SecurityOpt",
                json!(["seccomp=unconfined", "no-new-privileges"]),
                security,
            ),
            ("/HostConfig/IpcMode", json!("host"), shared),
            ("/HostConfig/IpcMode", json!("container:abc"), shared),
            ("/HostConfig/CgroupnsMode", json!("host"), shared),
            (
                "/HostConfig/UsernsMode",
                json!("host"),
                "the user namespace is shared",
            ),
            ("/Config/User", json!("0:0"), "the container user differs"),
            (
                "/Config/Labels/blindhunk.run",
                json!("r2"),
                "the run label is missing",
            ),
            ("/HostConfig/Binds", json!(["/:/host"]), added),
            (
                "/HostConfig/Devices",
                json!([{"PathOnHost": "/dev/kmsg"}]),
                added,
            ),
            (
                "/HostConfig/PidMode",
                json!("host"),
                "the pid namespace is shared",
            ),
            ("/HostConfig/Memory", json!(0), "the memory limit differs"),
            (
                "/HostConfig/OomKillDisable",
                json!(true),
                "the memory limit differs",
            ),
            (
                "/HostConfig/MemorySwap",
                json!(-1),
                "swap is not capped at the memory limit",
            ),
            (
                "/HostConfig/PidsLimit",
                json!(null),
                "the process limit differs",
            ),
            ("/HostConfig/NanoCpus", json!(0), "the cpu rate differs"),
            ("/HostConfig/Ulimits", json!(null), core),
            (
                "/HostConfig/Ulimits",
                json!([{"Name": "core", "Soft": -1, "Hard": 1}]),
                core,
            ),
            (
                "/HostConfig/Ulimits",
                json!([{"Name": "core", "Soft": 1, "Hard": -1}]),
                core,
            ),
            (
                "/HostConfig/Ulimits",
                json!([{"Name": "nofile", "Soft": 1, "Hard": 1}]),
                core,
            ),
            (
                "/HostConfig/LogConfig/Type",
                json!("json-file"),
                "the container logs to the host",
            ),
            (
                "/Config/Env",
                json!(["http_proxy=http://proxy"]),
                "a proxy setting reached the container",
            ),
            ("/HostConfig/Tmpfs/~1dev~1shm", json!("rw"), tmpfs_differs),
            (
                "/HostConfig/Tmpfs",
                json!({"/scratch": good["HostConfig"]["Tmpfs"]["/scratch"]}),
                tmpfs_differs,
            ),
            (
                "/Mounts",
                json!([inputs, bind("/nonexistent/y", "/extra", false)]),
                &format!(r#"mounts are [("/extra", false), ("/inputs", false)], {want}"#),
            ),
            ("/Mounts", json!([]), &format!("mounts are [], {want}")),
            (
                "/Mounts/0/RW",
                json!(true),
                &format!(r#"mounts are [("/inputs", true)], {want}"#),
            ),
            ("/Mounts/0/Type", json!("volume"), plain),
            ("/Mounts/0/Source", json!(socket), plain),
        ] {
            refused(&plan, &good, pointer, value, why);
        }
        // A run reads its dependencies and never writes them.
        let mut good = good_inspect();
        good["Mounts"] = json!([inputs, bind("/nonexistent/d", "/deps", false)]);
        let deps = sample_plan(true);
        verify(&deps, &good, "r1", NOBODY).unwrap();
        let why = r#"mounts are [("/deps", true), ("/inputs", false)], not [("/deps", false), ("/inputs", false)]"#;
        refused(&deps, &good, "/Mounts/1/RW", json!(true), why);
        // A preparation has the bridge network, `/lock` for inputs and a writable `/deps`.
        let mut prepare = sample_plan(true);
        prepare.kind = PlanKind::Prepare;
        let mut good = good_inspect();
        good["HostConfig"]["NetworkMode"] = "bridge".into();
        good["HostConfig"]["Tmpfs"] = json!({
            "/tmp": "rw,nosuid,nodev,size=268435456,nr_inodes=10000,mode=1777",
            "/dev/shm": "rw,noexec,nosuid,nodev,size=268435456,nr_inodes=10000,mode=1777"
        });
        let lock = bind("/nonexistent/x", "/lock", false);
        good["Mounts"] = json!([lock, bind("/nonexistent/d", "/deps", true)]);
        verify(&prepare, &good, "r1", NOBODY).unwrap();
        let want = r#"not [("/deps", true), ("/lock", false)]"#;
        for (pointer, value, why) in [
            (
                "/HostConfig/NetworkMode",
                json!("none"),
                "the network mode differs",
            ),
            (
                "/Mounts/0/Destination",
                json!("/inputs"),
                &format!(r#"mounts are [("/deps", true), ("/inputs", false)], {want}"#),
            ),
            (
                "/Mounts/0/RW",
                json!(true),
                &format!(r#"mounts are [("/deps", true), ("/lock", true)], {want}"#),
            ),
            (
                "/Mounts/1/RW",
                json!(false),
                &format!(r#"mounts are [("/deps", false), ("/lock", false)], {want}"#),
            ),
        ] {
            refused(&prepare, &good, pointer, value, why);
        }
        // A zero cap is no cap, even when docker records exactly that.
        for (zero, field, why) in [
            (
                (|p: &mut Plan| p.caps.memory = 0) as fn(&mut Plan),
                &["Memory", "MemorySwap"][..],
                "the memory limit differs",
            ),
            (
                |p| p.caps.processes = 0,
                &["PidsLimit"],
                "the process limit differs",
            ),
            (
                |p| p.caps.cpu_rate = Some(0),
                &["NanoCpus"],
                "the cpu rate differs",
            ),
            // Docker records a zero scratch cap as a tmpfs of size 0.
            (|p| p.caps.scratch_bytes = 0, &[], tmpfs_differs),
            (|p| p.caps.scratch_files = 0, &[], tmpfs_differs),
        ] {
            let mut unlimited = sample_plan(false);
            zero(&mut unlimited);
            let mut inspect = good_inspect();
            for field in field {
                inspect["HostConfig"][*field] = 0.into();
            }
            for (at, _, options) in tmpfs(&unlimited) {
                inspect["HostConfig"]["Tmpfs"][at] = options.into();
            }
            let got = verify(&unlimited, &inspect, "r1", NOBODY);
            assert_eq!(got, Err(why.to_string()));
        }
    }

    /// An entry the request did not name is a recorded refusal, never dropped: a header the reader
    /// could not attribute to a path leaves a truncated name behind.
    #[test]
    fn unmatched_archive_entries_are_recorded_refusals() {
        let chain = ["a".to_string(), "a/b".to_string()];
        let items = vec![
            tar::Item::Dir { name: "a".into() },
            tar::Item::File {
                name: "a/b".into(),
                data: b"x".to_vec(),
            },
            tar::Item::Rejected {
                name: "a/zz".into(),
                reason: "unsupported entry type".into(),
            },
            tar::Item::File {
                name: "stray".into(),
                data: Vec::new(),
            },
        ];
        let (judged, extra) = judge(&chain, items);
        assert!(matches!(judged, Judged::File(ref d) if d == b"x"));
        let extra: Vec<(String, String)> = extra
            .iter()
            .map(|s| (s.rel.display().to_string(), s.reason.clone()))
            .collect();
        assert_eq!(
            extra,
            [
                (
                    "a/zz".to_string(),
                    "unexpected archive entry: unsupported entry type".to_string()
                ),
                (
                    "stray".to_string(),
                    "unexpected archive entry: not requested".to_string()
                ),
            ]
        );
    }
}
