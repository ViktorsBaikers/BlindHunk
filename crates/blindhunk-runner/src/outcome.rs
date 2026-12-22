//! What a run reports: termination, bounded output, the execution record and the observer hooks.

use crate::plan::{Plan, Tier};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

pub const TRUSTED_LOCAL_NOTE: &str = "trusted-local: argv-only approved runner, sanitized environment, private scratch copy, time and output limits; this is not hostile-code containment: the network stays open, absolute paths outside scratch stay readable and writable, with your user's rights, a Git worktree alone provides checkout separation only, and polled caps may overshoot by one poll interval before the kill";
pub const ISOLATED_NOTE: &str = "isolated: OCI container from a digest-pinned image with no network, read-only inputs and dependencies, private tmpfs scratch, all capabilities dropped, no-new-privileges and a non-root user; the host kernel is shared, so this is not a hostile multi-tenant sandbox";
pub const INSPECT_NOTE: &str = "inspect: no project code runs at this tier";

/// How the reason of a run that could not write its journal starts.
pub const JOURNAL_FAILED: &str = "cannot journal the run";

/// Residual risks recorded in `execution.residual_risks`, per tier.
pub const TRUSTED_LOCAL_RISKS: [&str; 5] = [
    "the network stays open and absolute paths outside scratch stay readable and writable, with your user's rights",
    "a descendant whose parent exited before it was journaled can survive a crash",
    "polled caps may overshoot by one poll interval before the kill",
    "a scratch tree deeper than 128 levels cannot be measured and ends the run as budget_unobservable",
    "code that sets out to can leave a process running after the run, for example through systemd, cron or Docker",
];
/// Added to the risks of a trusted-local run where `/proc` hides processes, or may.
pub const HIDEPID_RISK: &str = "/proc hides processes on this host (hidepid), so a process that is or becomes non-dumpable can escape the limits and outlive the run";
pub const ISOLATED_RISKS: [&str; 2] = [
    "the host kernel is shared, so this is not a hostile multi-tenant sandbox",
    "code that lowers its core limit to 0 can start a piped core_pattern helper on the host, which decides itself whether it stores the dump",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cap {
    WallTime,
    Stdout,
    Stderr,
    ScratchBytes,
    ScratchFiles,
    FileSize,
    Memory,
    Processes,
    CpuTime,
    CpuRate,
    ArtifactCount,
    ArtifactBytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapStatus {
    Enforced,
    Detected,
    NotEnforced,
}

/// `limit` is in milliseconds for the time caps `wall_time` and `cpu_time`, a CPU count for
/// `cpu_rate`, and bytes or a count for every other cap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapRecord {
    pub cap: Cap,
    pub limit: u64,
    pub status: CapStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Local,
    Docker,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityRow {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityCheck {
    pub passed: bool,
    pub checks: Vec<CapabilityRow>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalCode {
    TierForbidsExecution,
    RunnerNotApproved,
    IsolationUnavailable,
    IsolationRequired,
    UnsupportedPlatform,
}

impl RefusalCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TierForbidsExecution => "tier_forbids_execution",
            Self::RunnerNotApproved => "runner_not_approved",
            Self::IsolationUnavailable => "isolation_unavailable",
            Self::IsolationRequired => "isolation_required",
            Self::UnsupportedPlatform => "unsupported_platform",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: RefusalCode,
    /// Names the command that fixes the refusal.
    pub remedy: String,
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Execution {
    pub tier: Tier,
    pub backend: Backend,
    pub image: Option<String>,
    pub caps: Vec<CapRecord>,
    pub capability_check: Option<CapabilityCheck>,
    pub containment_note: String,
    pub refusals: Vec<Refusal>,
    pub residual_risks: Vec<String>,
    pub recovered_runs: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Termination {
    Exited(i32),
    Signaled(i32),
    Timeout,
    CapExceeded(Cap),
    Cancelled,
    BudgetUnobservable(String),
    Refused(Refusal),
    Error(String),
}

/// A scratch that would not go makes an ending that could pass an error; any other ending keeps
/// its cause. Either way the reason comes back, to be told beside it.
pub(crate) fn leftover(ending: &mut Termination, error: io::Error) -> String {
    let why = error.to_string();
    if matches!(ending, Termination::Exited(_) | Termination::Signaled(_)) {
        *ending = Termination::Error(why.clone());
    }
    why
}

/// Puts a leftover in the report and tells it on stderr.
pub(crate) fn note_leftover(execution: &mut Execution, why: &str) {
    let note = format!("left behind: {}", why.replace(char::is_control, " "));
    eprintln!("warning: {note}");
    execution.residual_risks.push(note);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artifact {
    pub rel: PathBuf,
    pub bytes: Vec<u8>,
}

/// An input or artifact the guards left out, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub rel: PathBuf,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunResult {
    pub run_id: String,
    pub termination: Termination,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub artifacts: Vec<Artifact>,
    pub refused_artifacts: Vec<Skipped>,
    pub skipped_inputs: Vec<Skipped>,
    /// Where `Arg::Work` resolved, for rewriting paths in child output.
    pub work_path: PathBuf,
    pub duration: Duration,
    pub execution: Execution,
}

impl RunResult {
    /// A refusal: nothing ran, so no output, caps or artifacts exist.
    pub fn refused(run_id: String, plan: &Plan, refusal: Refusal) -> Self {
        let (backend, containment_note) = match plan.tier {
            Tier::Inspect => (Backend::Local, INSPECT_NOTE),
            Tier::TrustedLocal => (Backend::Local, TRUSTED_LOCAL_NOTE),
            Tier::Isolated => (Backend::Docker, ISOLATED_NOTE),
        };
        Self {
            run_id,
            termination: Termination::Refused(refusal.clone()),
            stdout: Vec::new(),
            stderr: Vec::new(),
            artifacts: Vec::new(),
            refused_artifacts: Vec::new(),
            skipped_inputs: Vec::new(),
            work_path: PathBuf::new(),
            duration: Duration::ZERO,
            execution: Execution {
                tier: plan.tier,
                backend,
                image: plan
                    .mapping
                    .image
                    .as_ref()
                    .filter(|_| plan.tier == Tier::Isolated)
                    .map(|i| i.0.clone()),
                caps: Vec::new(),
                capability_check: None,
                containment_note: containment_note.into(),
                refusals: vec![refusal],
                residual_risks: Vec::new(),
                recovered_runs: 0,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Start {
    pub run_id: String,
    pub tier: Tier,
    pub temp_root: PathBuf,
    pub scratch: PathBuf,
    pub container: Option<String>,
    pub label: Option<String>,
    /// The id of the Docker daemon that holds `container`; empty where it did not answer.
    pub daemon: Option<String>,
}

/// Hooks a backend calls as a run progresses. A failing `on_start` or `on_root` means the child
/// never starts. Defaults do nothing.
pub trait RunObserver: Send + Sync {
    fn on_start(&self, _start: &Start) -> io::Result<()> {
        Ok(())
    }
    fn on_root(&self, _pid: u32, _starttime: u64, _pgid: u32) -> io::Result<()> {
        Ok(())
    }
    fn on_proc(&self, _pid: u32, _starttime: u64, _pgid: u32) {}
    fn on_container(&self, _id: &str) {}
    /// Once per 100 ms tick while the plan runs.
    fn on_poll(&self, _tick: u64) {}
    fn on_end(&self) {}
}
