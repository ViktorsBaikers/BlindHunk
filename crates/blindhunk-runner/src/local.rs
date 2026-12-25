//! Trusted-local backend: a private scratch copy, the sanitized environment, an own session, a
//! subreaper `/proc` walk that tracks and kills every descendant, and cleanup on every path.
//!
//! Contract for in-process spawners: while a run is active, nothing else in this process may
//! start a child that calls `setsid`. A `setsid` child of this process that starts mid-run sits
//! in a session of its own, which is exactly how an orphan of a run looks, so the last-out sweep
//! kills it. Children in this process's own session are never touched.

pub mod procfs;

use crate::audit;
use crate::drain::{CUT, Drain};
use crate::env::child_env;
use crate::outcome::{
    Artifact, Backend, Cap, CapRecord, CapStatus, Execution, HIDEPID_RISK, JOURNAL_FAILED,
    RunObserver, RunResult, Skipped, Start, TRUSTED_LOCAL_NOTE, TRUSTED_LOCAL_RISKS, Termination,
    leftover, note_leftover,
};
use crate::plan::{Caps, Context, Plan, resolve_argv};
use crate::scratch::{self, Mode, Scratch};
use procfs::{Adopt, Identity};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(100);
const SLICE: Duration = Duration::from_millis(10);
const GRACE: Duration = Duration::from_secs(2);
const REAP: Duration = Duration::from_secs(5);
const STOP_SWEEPS: usize = 10;
const NOFILE: libc::rlim_t = 1024;
const SCRATCH_DIRS: [&str; 7] = [
    "home",
    "tmp",
    "xdg/config",
    "xdg/cache",
    "xdg/data",
    "xdg/state",
    "xdg/runtime",
];

/// Runs in this process, and when the first of the current batch started. The last run out
/// sweeps what no run could attribute to itself; the sweep holds the lock, so no run starts
/// during it.
struct Batch {
    count: usize,
    since: u64,
}

static ACTIVE: Mutex<Batch> = Mutex::new(Batch {
    count: 0,
    since: u64::MAX,
});

/// One spawn at a time: a child forked while another run's pipes exist would hold their write
/// ends open, and two runs whose journals fail could then wait on each other forever.
static SPAWN: Mutex<()> = Mutex::new(());

fn batch() -> MutexGuard<'static, Batch> {
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Active {
    proc_root: PathBuf,
    ended: bool,
    /// What could not be read before this run's root started.
    before: Vec<procfs::Unreadable>,
}

impl Active {
    fn begin(proc_root: &Path) -> Self {
        batch().count += 1;
        Self {
            proc_root: proc_root.to_path_buf(),
            ended: false,
            before: procfs::list_all(proc_root).map(|t| t.1).unwrap_or_default(),
        }
    }

    /// The sweep of `drop`, before the output is read, so that a stray holding it is gone. With
    /// another run on, the stray stays and the output counts as cut.
    fn sweep_if_last(&self) {
        let batch = batch();
        if cfg!(target_os = "linux") && batch.count == 1 && batch.since != u64::MAX {
            sweep_strays(&self.proc_root, batch.since);
        }
    }

    fn note_root(&self, starttime: u64) {
        let mut batch = batch();
        batch.since = batch.since.min(starttime);
    }
}

impl Active {
    /// Leaves the batch; the last one out sweeps it and hands back the strays still there.
    fn end(&mut self) -> Vec<u32> {
        if std::mem::replace(&mut self.ended, true) {
            return Vec::new();
        }
        let mut batch = batch();
        batch.count -= 1;
        if batch.count == 0 {
            let since = std::mem::replace(&mut batch.since, u64::MAX);
            if cfg!(target_os = "linux") && since != u64::MAX {
                return sweep_strays(&self.proc_root, since);
            }
        }
        Vec::new()
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.end();
    }
}

fn my_session() -> u32 {
    // SAFETY: `getsid(0)` reads this process's session id.
    unsafe { libc::getsid(0) as u32 }
}

/// Kills what a finished batch left behind in a session no run tracked, such as an orphan of a
/// `setsid` child that exited before it was ever seen. Only children of this process that
/// started during the batch qualify.
fn sweep_strays(proc_root: &Path, since: u64) -> Vec<u32> {
    let Ok(table) = procfs::list(proc_root) else {
        return Vec::new();
    };
    let strays = procfs::strays(&table, std::process::id(), my_session(), since);
    if strays.is_empty() {
        return Vec::new();
    }
    let mut swarm = Swarm::new(proc_root, strays, 0, None);
    swarm.stop_sweep(None);
    swarm.signal(libc::SIGKILL);
    swarm.wait_dead();
    swarm.reap();
    let left = swarm.tracked.iter().filter(|id| survives(proc_root, id));
    left.map(|id| id.pid).collect()
}

/// Whether `id` is not known to be gone: still running, or of this user and unreadable.
fn survives(proc_root: &Path, id: &Identity) -> bool {
    match procfs::record(proc_root, id.pid) {
        Ok(stat) => {
            stat.is_some_and(|s| s.starttime == id.starttime && !matches!(s.state, 'Z' | 'X'))
        }
        Err(_) => procfs::own_since(proc_root, id.pid).is_some(),
    }
}

fn still_running(pid: u32) -> String {
    format!("process {pid} is still running or cannot be read")
}

struct Done {
    termination: Termination,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    artifacts: Vec<Artifact>,
    refused_artifacts: Vec<Skipped>,
    skipped_inputs: Vec<Skipped>,
    work_path: PathBuf,
    /// Why the scratch is still there.
    leftover: Option<String>,
}

impl Done {
    fn new(termination: Termination, work_path: PathBuf) -> Self {
        Self {
            termination,
            stdout: Vec::new(),
            stderr: Vec::new(),
            artifacts: Vec::new(),
            refused_artifacts: Vec::new(),
            skipped_inputs: Vec::new(),
            work_path,
            leftover: None,
        }
    }

    fn error(msg: String, work_path: PathBuf) -> Self {
        Self::new(Termination::Error(msg), work_path)
    }
}

/// Memory, process count and scratch are measured from `/proc` and a scratch walk, which only
/// Linux offers; elsewhere those caps are not enforced at all.
const POLLED: bool = cfg!(target_os = "linux");

/// One record per cap, each status no stronger than its mechanism. Limits are in milliseconds
/// for time caps. `cpu_rate` has no trusted-local mechanism: `RLIMIT_CPU` caps CPU time only.
fn cap_records(plan: &Plan) -> Vec<CapRecord> {
    let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
    let record = |cap, limit, status| CapRecord { cap, limit, status };
    let enforced = |cap, limit| record(cap, limit, CapStatus::Enforced);
    let polled = |cap, limit| {
        let status = if POLLED {
            CapStatus::Detected
        } else {
            CapStatus::NotEnforced
        };
        record(cap, limit, status)
    };
    let caps = &plan.caps;
    vec![
        enforced(Cap::WallTime, ms(caps.wall_time)),
        enforced(Cap::Stdout, caps.stdout),
        enforced(Cap::Stderr, caps.stderr),
        polled(Cap::ScratchBytes, caps.scratch_bytes),
        polled(Cap::ScratchFiles, caps.scratch_files),
        enforced(Cap::FileSize, caps.scratch_bytes),
        polled(Cap::Memory, caps.memory),
        polled(Cap::Processes, caps.processes),
        enforced(Cap::CpuTime, ms(caps.cpu_time)),
        record(
            Cap::CpuRate,
            caps.cpu_rate_in_force(),
            CapStatus::NotEnforced,
        ),
        enforced(Cap::ArtifactCount, caps.artifact_count),
        enforced(Cap::ArtifactBytes, caps.artifact_bytes),
    ]
}

/// Runs `plan` to the end and cleans up on every path. See the module docs: no other code in this
/// process may spawn a `setsid` child while a run is active.
pub(crate) fn run(plan: &Plan, ctx: &Context) -> RunResult {
    let started = Instant::now();
    let mut active = Active::begin(&ctx.proc_root);
    let mut scratch = None;
    let mut done = go(plan, ctx, &active, &mut scratch);
    // Strays are swept first, so nothing still writes into what is about to go.
    let strays = active.end();
    let mut left: Vec<String> = done.leftover.take().into_iter().collect();
    for stray in strays.into_iter().map(still_running) {
        if !left.iter().any(|why| why.contains(&stray)) {
            left.push(stray);
        }
    }
    // Here, so that a return from anywhere in `go` names a scratch it leaves.
    if let Some(Err(e)) = scratch.map(|s: Scratch| s.remove()) {
        left.push(e.to_string());
    }
    if !left.is_empty() {
        let why = io::Error::other(left.join("; "));
        done.leftover = Some(leftover(&mut done.termination, why));
    }
    // Scratch, processes and the active count are gone by now; only then is the run over.
    if let Some(observer) = &ctx.observer {
        observer.on_end();
    }
    let mut result = RunResult {
        run_id: ctx.run_id.clone(),
        termination: done.termination,
        stdout: done.stdout,
        stderr: done.stderr,
        artifacts: done.artifacts,
        refused_artifacts: done.refused_artifacts,
        skipped_inputs: done.skipped_inputs,
        work_path: done.work_path,
        duration: started.elapsed(),
        execution: Execution {
            tier: plan.tier,
            backend: Backend::Local,
            image: None,
            caps: cap_records(plan),
            capability_check: None,
            containment_note: TRUSTED_LOCAL_NOTE.into(),
            refusals: Vec::new(),
            residual_risks: TRUSTED_LOCAL_RISKS.map(String::from).to_vec(),
            recovered_runs: 0,
        },
    };
    if POLLED && procfs::hides(&ctx.proc_root) {
        result.execution.residual_risks.push(HIDEPID_RISK.into());
    }
    if let Some(why) = done.leftover {
        note_leftover(&mut result.execution, &why);
    }
    result
}

fn go(plan: &Plan, ctx: &Context, active: &Active, kept: &mut Option<Scratch>) -> Done {
    let scratch = &*kept.insert(match Scratch::create(&ctx.temp_root, Mode::Private) {
        Ok(scratch) => scratch,
        Err(e) => {
            let msg = format!(
                "cannot create scratch under {}: {e}",
                ctx.temp_root.display()
            );
            return Done::error(msg, PathBuf::new());
        }
    });
    let work = scratch.work();
    let fail = |msg: String| Done::error(msg, work.clone());
    if !scratch::clean_rel(&plan.cwd) {
        return fail("cwd leaves the work directory".into());
    }
    let cwd = Path::new("work").join(&plan.cwd);
    for rel in SCRATCH_DIRS.iter().map(Path::new).chain([cwd.as_path()]) {
        if let Err(e) = scratch.mkdirs(rel) {
            return fail(format!("cannot prepare scratch: {e}"));
        }
    }
    let start = Start {
        run_id: ctx.run_id.clone(),
        tier: plan.tier,
        temp_root: ctx.temp_root.clone(),
        scratch: scratch.path().to_path_buf(),
        container: None,
        label: None,
        daemon: None,
    };
    if let Some(Err(e)) = ctx.observer.as_ref().map(|o| o.on_start(&start)) {
        return fail(format!("{JOURNAL_FAILED}: {e}"));
    }
    let skipped_inputs = scratch.import(&plan.inputs);
    let Some(argv) = resolve_argv(&plan.argv, work.display()) else {
        return fail("argv holds a path outside the work directory or tool output".into());
    };
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(scratch.path().join(&cwd))
        .env_clear()
        .envs(child_env(&plan.env, scratch.path()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut done = supervise(plan, ctx, cmd, &argv, scratch, active);
    if matches!(
        done.termination,
        Termination::Exited(_) | Termination::Signaled(_)
    ) {
        let (artifacts, refused, capped) = scratch.collect(&plan.artifacts, &plan.caps);
        done.refused_artifacts = refused;
        // A run that broke an artifact cap is inconclusive and hands back no partial artifacts.
        match capped {
            Some(cap) => done.termination = Termination::CapExceeded(cap),
            None => done.artifacts = artifacts,
        }
    }
    done.skipped_inputs = skipped_inputs;
    done
}

/// Why a run is ended by the supervisor rather than by the child.
enum Stop {
    Wall,
    Cancel,
    Cap(Cap),
    Unobservable(String),
}

enum Failure {
    /// The root's `/proc` entry or the `/proc` directory could not be read.
    Unobservable(String),
    Journal(String),
    /// The child never wrote its pid; the spawn error says why.
    Gone,
}

fn cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors `pipe2` writes.
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    // SAFETY: as above; the flag is set right after on each fresh descriptor.
    #[cfg(not(target_os = "linux"))]
    let rc = unsafe {
        let rc = libc::pipe(fds.as_mut_ptr());
        for fd in fds {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        rc
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors are fresh and owned by nothing else.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn become_subreaper() -> bool {
    #[cfg(target_os = "linux")]
    {
        static ONCE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        // SAFETY: `prctl` with this option reads only its integer arguments.
        *ONCE.get_or_init(|| unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == 0)
    }
    #[cfg(not(target_os = "linux"))]
    true
}

/// The parent half of the pid side channel: reads the blocked child's pid, journals the root and
/// then releases the child. Any failure drops `go`, so the child sees EOF and never execs.
fn handshake(
    pids: OwnedFd,
    go: OwnedFd,
    proc_root: &Path,
    observer: Option<&dyn RunObserver>,
) -> Result<Identity, Failure> {
    let mut raw = [0u8; 4];
    File::from(pids)
        .read_exact(&mut raw)
        .map_err(|_| Failure::Gone)?;
    let pid = u32::from_ne_bytes(raw);
    let root = if cfg!(target_os = "linux") {
        procfs::read_stat(proc_root, pid)
            .ok_or_else(|| {
                Failure::Unobservable(format!("cannot read {}/{pid}/stat", proc_root.display()))
            })?
            .identity(pid)
    } else {
        Identity {
            pid,
            starttime: 0,
            pgid: pid,
            session: pid,
        }
    };
    if let Some(observer) = observer {
        observer
            .on_root(pid, root.starttime, root.pgid)
            .map_err(|e| Failure::Journal(e.to_string()))?;
    }
    File::from(go).write_all(&[1]).map_err(|_| Failure::Gone)?;
    Ok(root)
}

/// The identities of one tree of processes and the means to signal and reap them.
struct Swarm<'a> {
    proc_root: &'a Path,
    tracked: Vec<Identity>,
    /// The leading identities that are never pruned (the root of a run).
    keep: usize,
    observer: Option<&'a dyn RunObserver>,
    /// For each process (past the `keep` leading ones) still present at the last scan that saw it:
    /// its CPU time in clock ticks and when that scan ran.
    seen: HashMap<(u32, u64), (u64, Instant)>,
    /// The most CPU any process that has since gone can have used: what its last scan saw (plus
    /// one tick, as `/proc` truncates), plus the time until the scan that found it gone (it can
    /// use no more CPU than time passed).
    gone_peak: Duration,
    /// When the swarm was last scanned and the longest gap between two scans: a process never
    /// seen lived and died inside one gap.
    last_scan: Instant,
    max_gap: Duration,
    /// Unreadable processes that are no evidence about this run, unless tracked.
    before: Vec<procfs::Unreadable>,
    /// A process whose record the last scan could not read: the caps cannot be measured.
    unreadable: Option<u32>,
}

fn ticks_to_duration(ticks: u64) -> Duration {
    Duration::from_secs_f64(ticks as f64 / procfs::clock_ticks_per_second() as f64)
}

impl<'a> Swarm<'a> {
    fn new(
        proc_root: &'a Path,
        tracked: Vec<Identity>,
        keep: usize,
        observer: Option<&'a dyn RunObserver>,
    ) -> Self {
        Self {
            proc_root,
            tracked,
            keep,
            observer,
            seen: HashMap::new(),
            gone_peak: Duration::ZERO,
            last_scan: Instant::now(),
            max_gap: Duration::ZERO,
            before: Vec::new(),
            unreadable: None,
        }
    }
}

impl Swarm<'_> {
    /// Adds every new descendant and every orphan of a tracked session, reports each to the
    /// observer, drops identities that no longer exist, and bounds the CPU of each process per
    /// process (see `seen`). Returns how many identities were new.
    fn scan(&mut self) -> io::Result<usize> {
        if !cfg!(target_os = "linux") {
            return Ok(0);
        }
        let (table, unreadable) = procfs::list_all(self.proc_root)?;
        let tracked = |pid| self.tracked.iter().any(|id| id.pid == pid);
        self.unreadable = unreadable
            .iter()
            .find(|u| !self.before.contains(u) || tracked(u.0))
            .map(|u| u.0);
        let now = Instant::now();
        self.max_gap = self.max_gap.max(now - self.last_scan);
        self.last_scan = now;
        let adopt = Adopt {
            me: std::process::id(),
            my_session: my_session(),
        };
        let found = procfs::descendants(&table, &self.tracked, Some(adopt));
        let present: HashMap<(u32, u64), u64> = table
            .iter()
            .map(|(p, s)| ((*p, s.starttime), s.cpu_ticks))
            .collect();
        for id in self.tracked.iter().skip(self.keep) {
            let key = (id.pid, id.starttime);
            match present.get(&key) {
                Some(ticks) => {
                    self.seen.insert(key, (*ticks, now));
                }
                None => {
                    if let Some((ticks, at)) = self.seen.remove(&key) {
                        let bound = ticks_to_duration(ticks + 1).saturating_add(now - at);
                        self.gone_peak = self.gone_peak.max(bound);
                    }
                }
            }
        }
        let mut index = 0;
        self.tracked.retain(|id| {
            index += 1;
            index <= self.keep
                || present.contains_key(&(id.pid, id.starttime))
                || unreadable.iter().any(|u| u.0 == id.pid)
        });
        let new = found.len();
        for id in found {
            if let Some(observer) = self.observer {
                observer.on_proc(id.pid, id.starttime, id.pgid);
            }
            let key = (id.pid, id.starttime);
            if let Some(ticks) = present.get(&key) {
                self.seen.insert(key, (*ticks, now));
            }
            self.tracked.push(id);
        }
        Ok(new)
    }

    /// The most CPU any single process (the root aside, whose exact time is known) can have
    /// used: for each, what was seen plus the time since it was last seen.
    fn peak_bound(&self) -> Duration {
        let now = Instant::now();
        self.seen
            .values()
            .map(|(ticks, at)| ticks_to_duration(*ticks + 1).saturating_add(now - *at))
            .fold(self.gone_peak, Duration::max)
    }

    /// Tree RSS in bytes (the sum over every live tracked process) and how many are live.
    fn load(&self) -> (u64, u64) {
        let live = self
            .tracked
            .iter()
            .filter(|id| procfs::is_alive(self.proc_root, id));
        live.fold((0, 0), |(rss, count), id| {
            let mine = procfs::rss_bytes(self.proc_root, id.pid).unwrap_or(0);
            (rss.saturating_add(mine), count + 1)
        })
    }

    fn any_alive(&self) -> bool {
        self.tracked
            .iter()
            .any(|id| procfs::is_alive(self.proc_root, id))
    }

    fn signal(&self, signal: i32) {
        for id in &self.tracked {
            procfs::kill_identity(self.proc_root, id, signal);
        }
    }

    /// True once every live identity is stopped (or gone); bounded, since a process in an
    /// uninterruptible wait may not stop.
    fn wait_stopped(&self) {
        let running = |id: &Identity| {
            procfs::read_stat(self.proc_root, id.pid).is_some_and(|s| {
                s.starttime == id.starttime && !matches!(s.state, 'T' | 't' | 'Z' | 'X')
            })
        };
        for _ in 0..100 {
            if !self.tracked.iter().any(running) {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Stops everything known, waits until it is stopped, and scans: only a scan taken after the
    /// stop that finds nothing new proves nothing is still forking. `group` is also signalled.
    /// A scan that fails counts as finding nothing; the kill that follows still uses what is known.
    fn stop_sweep(&mut self, group: Option<libc::pid_t>) {
        for _ in 0..STOP_SWEEPS {
            self.signal(libc::SIGSTOP);
            if let Some(group) = group {
                // SAFETY: plain `kill` on the root's own, still unreaped, group.
                unsafe { libc::kill(-group, libc::SIGSTOP) };
            }
            self.wait_stopped();
            if self.scan().unwrap_or(0) == 0 {
                return;
            }
        }
    }

    fn wait_dead(&self) {
        let end = Instant::now() + REAP;
        while self.any_alive() && Instant::now() < end {
            std::thread::sleep(SLICE);
        }
    }

    /// Reaps dead descendants that were reparented to this process; only the exact identity.
    fn reap(&self) {
        for id in &self.tracked {
            let zombie = procfs::read_stat(self.proc_root, id.pid)
                .is_some_and(|s| s.starttime == id.starttime && s.state == 'Z');
            if zombie {
                let mut status = 0;
                // SAFETY: `waitpid` on one pid, never -1, that is a zombie of this identity.
                unsafe { libc::waitpid(id.pid as libc::pid_t, &mut status, libc::WNOHANG) };
            }
        }
    }
}

/// A run's root process and its swarm. Dropping it kills the tree, so a panic in an observer
/// cannot leave a process behind.
struct Live<'a> {
    pid: u32,
    /// The root's wait status, once reaped; `None` after it was reaped by someone else.
    status: Option<ExitStatus>,
    /// The root's own CPU time in clock ticks (children it waited for not included), read from
    /// its zombie `/proc` entry just before it was reaped.
    root_ticks: Option<u64>,
    /// The CPU time of the children the root waited for, from the same zombie entry.
    root_child_ticks: Option<u64>,
    ended: bool,
    swarm: Swarm<'a>,
    done: bool,
}

impl<'a> Live<'a> {
    fn new(
        child: &Child,
        root: Identity,
        proc_root: &'a Path,
        observer: Option<&'a dyn RunObserver>,
    ) -> Self {
        Self {
            pid: child.id(),
            status: None,
            ended: false,
            root_ticks: None,
            root_child_ticks: None,
            swarm: Swarm::new(proc_root, vec![root], 1, observer),
            done: false,
        }
    }

    fn root_gone(&mut self) -> bool {
        if self.ended {
            return true;
        }
        #[cfg(target_os = "linux")]
        {
            // Peek without reaping: a zombie's `/proc` stat holds its final own CPU time, which
            // `wait4` rusage would mix with that of the children it reaped.
            // SAFETY: `siginfo_t` is plain data and `waitid` fills it; the id is this run's own child.
            let (rc, exited) = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let rc = libc::waitid(
                    libc::P_PID,
                    self.pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                );
                (rc, info.si_pid() != 0)
            };
            if rc == 0 && exited {
                let zombie =
                    procfs::read_stat(self.swarm.proc_root, self.pid).filter(|s| s.state == 'Z');
                self.root_ticks = zombie.map(|s| s.cpu_ticks);
                self.root_child_ticks = zombie.map(|s| s.child_ticks);
            }
        }
        let mut raw = 0;
        loop {
            // SAFETY: `waitpid` on this run's own child pid, never -1, with a valid out pointer.
            let rc = unsafe { libc::waitpid(self.pid as libc::pid_t, &mut raw, libc::WNOHANG) };
            if rc == 0 {
                return false;
            }
            if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            self.ended = true;
            if rc > 0 {
                self.status = Some(ExitStatus::from_raw(raw));
            }
            return true;
        }
    }

    /// The tracked processes not known to be gone: still running, or of this user and unreadable.
    fn survivors(&self) -> Vec<u32> {
        let proc_root = self.swarm.proc_root;
        // A reaped root is gone, whatever now holds its pid.
        let tracked = self.swarm.tracked.iter().skip(usize::from(self.ended));
        tracked
            .filter(|id| survives(proc_root, id))
            .map(|id| id.pid)
            .collect()
    }

    fn alive(&mut self) -> bool {
        if cfg!(target_os = "linux") {
            self.swarm.any_alive()
        } else {
            !self.root_gone()
        }
    }

    fn group(&mut self) -> Option<libc::pid_t> {
        // The group goes only while the root is unreaped, so its id cannot belong to a stranger.
        (!self.root_gone()).then(|| self.swarm.tracked[0].pgid as libc::pid_t)
    }

    fn signal_group(&mut self, signal: i32) {
        if let Some(group) = self.group() {
            // SAFETY: plain `kill` on the root's own group.
            unsafe { libc::kill(-group, signal) };
        }
    }

    /// Timeout and cancel: SIGTERM, a grace period, then the stop sweep and SIGKILL. Otherwise
    /// straight to the sweep.
    fn kill_tree(&mut self, graceful: bool) {
        let _ = self.swarm.scan();
        if graceful {
            self.swarm.signal(libc::SIGTERM);
            self.signal_group(libc::SIGTERM);
            let end = Instant::now() + GRACE;
            while self.alive() && Instant::now() < end {
                std::thread::sleep(SLICE);
                let _ = self.swarm.scan();
            }
        }
        let group = self.group();
        self.swarm.stop_sweep(group);
        self.swarm.signal(libc::SIGKILL);
        self.signal_group(libc::SIGKILL);
        let end = Instant::now() + REAP;
        while Instant::now() < end {
            let gone = self.root_gone();
            if !self.alive() && gone {
                break;
            }
            // A straggler that forked just before it was stopped is found and killed too.
            let _ = self.swarm.scan();
            self.swarm.signal(libc::SIGKILL);
            std::thread::sleep(SLICE);
        }
        self.swarm.reap();
        self.done = true;
    }
}

impl Drop for Live<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.swarm.observer = None;
            self.kill_tree(false);
        }
    }
}

/// A real breach outranks a tree too deep to check: nothing below the depth limit is measured, but
/// no cap is known to be exceeded there either, so depth alone is unobservable, not a breach.
fn scratch_over(usage: &scratch::Usage, caps: &Caps) -> Option<Stop> {
    if usage.bytes > caps.scratch_bytes {
        Some(Stop::Cap(Cap::ScratchBytes))
    } else if usage.files > caps.scratch_files {
        Some(Stop::Cap(Cap::ScratchFiles))
    } else if usage.deep {
        Some(Stop::Unobservable(format!(
            "scratch deeper than {} levels cannot be measured",
            scratch::MAX_DEPTH
        )))
    } else {
        None
    }
}

/// The first polled cap the run is over: tree RSS, then live process count, then scratch. The
/// poll's walk skips what it cannot read, so a directory a child shuts for a moment never ends a
/// run; the final walk after the tree is dead (`final_scratch_cap`) catches what hid there.
fn polled_cap(swarm: &Swarm, scratch: &Scratch, caps: &Caps) -> Option<Stop> {
    let (rss, live) = swarm.load();
    if rss > caps.memory {
        Some(Stop::Cap(Cap::Memory))
    } else if live > caps.processes {
        Some(Stop::Cap(Cap::Processes))
    } else {
        scratch_over(
            &scratch.usage_within(caps.scratch_bytes, caps.scratch_files),
            caps,
        )
    }
}

/// With the tree dead and the scratch opened up: walks it once. Only a walk that still cannot
/// read what it must, which leaves the caps unchecked, is an error.
fn final_scratch_cap(scratch: &Scratch, caps: &Caps) -> Result<Option<Stop>, String> {
    let usage = scratch
        .usage_exact(caps.scratch_bytes, caps.scratch_files)
        .map_err(|e| e.to_string())?;
    Ok(scratch_over(&usage, caps))
}

/// `RLIMIT_CPU` works in whole seconds: the soft limit is the cap rounded up, SIGXCPU follows
/// when it is reached and SIGKILL one second later, at the hard limit.
fn cpu_limit_secs(cap: Duration) -> u64 {
    cap.as_secs()
        .saturating_add(u64::from(cap.subsec_nanos() > 0))
        .max(1)
}

/// True when a CPU reading shows a process reached a limit of `limit_secs`. The kernel compares
/// tick-sampled CPU time against the limit, while `/proc` shows scaled estimates that ran 4 to 9%
/// lower in measurement (a root killed at the 2 s hard limit read 1.82 to 1.92 s; children killed
/// by SIGXCPU at 1 s read 0.93 to 0.95 s in their parent's totals). The reading counts from 80%
/// of the limit, so a limit of whole seconds never lets a cap of a few hundred milliseconds
/// make an idle SIGKILL a cap death.
fn reaches(cpu: Duration, limit_secs: u64) -> bool {
    cpu >= Duration::from_millis(limit_secs.saturating_mul(800))
}

/// What the supervisor learned about CPU use.
struct Cpu {
    /// The root's own final CPU time, from its zombie `/proc` entry (children it reaped excluded).
    root: Option<Duration>,
    /// The most any process the scans saw can have used (see `Swarm::peak_bound`).
    peak: Duration,
    /// The CPU time of the children the root waited for.
    waited: Option<Duration>,
    /// The longest gap between two scans: a process no scan saw lived and died inside one.
    max_gap: Duration,
}

impl Cpu {
    /// True when a process of the run can have reached `limit_secs`: the root, one a scan saw, or
    /// one no scan saw (the children the root waited for used that much in total and a gap
    /// between scans was as long).
    fn some_reached(&self, limit_secs: u64) -> bool {
        // A child the shell reported on was waited for, so no scan's loose bound (stretched by a
        // stalled scan) can exceed what the root's children used in total.
        let seen = self.waited.map_or(self.peak, |w| self.peak.min(w));
        self.root.is_some_and(|c| reaches(c, limit_secs))
            || reaches(seen, limit_secs)
            || (self.waited.is_some_and(|w| reaches(w, limit_secs))
                && reaches(self.max_gap, limit_secs))
    }
}

/// A root ended by `RLIMIT_CPU` dies of SIGXCPU at the soft limit, or of SIGKILL at the hard limit
/// when it ignores SIGXCPU. The SIGKILL counts only when the root's own final CPU time reached
/// the hard limit. A shell reports a child's death by either signal as exit code 128 + the
/// signal: 152 counts when some process can have reached the soft limit, 137 when one can have
/// reached the hard limit (`Cpu::some_reached`). RLIMIT_CPU is per process, so a subtree that is
/// busy only in total proves nothing. `RLIMIT_FSIZE` kills with SIGXFSZ; a shell reports that as
/// exit code 153, and a child that ignores it gets EFBIG and exits on its own. Any non-zero
/// ending counts as the file-size cap only when `fsize_hit` finds a file at the limit.
fn finish(
    status: Option<ExitStatus>,
    cpu: &Cpu,
    cap: Duration,
    fsize_hit: impl Fn() -> bool,
) -> Termination {
    let Some(status) = status else {
        return Termination::Error("the root's exit status was lost".into());
    };
    let (soft, hard) = (cpu_limit_secs(cap), cpu_limit_secs(cap) + 1);
    match (status.code(), status.signal()) {
        (_, Some(libc::SIGXCPU)) => Termination::CapExceeded(Cap::CpuTime),
        (_, Some(libc::SIGKILL)) if cpu.root.is_some_and(|c| reaches(c, hard)) => {
            Termination::CapExceeded(Cap::CpuTime)
        }
        (Some(137), _) if cpu.some_reached(hard) => Termination::CapExceeded(Cap::CpuTime),
        (Some(152), _) if cpu.some_reached(soft) => Termination::CapExceeded(Cap::CpuTime),
        (_, Some(libc::SIGXFSZ)) => Termination::CapExceeded(Cap::FileSize),
        (code, _) if code != Some(0) && fsize_hit() => Termination::CapExceeded(Cap::FileSize),
        (Some(code), _) => Termination::Exited(code),
        (_, Some(signal)) => Termination::Signaled(signal),
        _ => Termination::Error("the child ended without a status".into()),
    }
}

fn supervise(
    plan: &Plan,
    ctx: &Context,
    mut cmd: Command,
    argv: &[String],
    scratch: &Scratch,
    active: &Active,
) -> Done {
    let work = &scratch.work();
    let fail = |msg: String| Done::error(msg, work.clone());
    if !become_subreaper() {
        return fail("cannot become a child subreaper".into());
    }
    let spawning = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    let pipes = cloexec_pipe().and_then(|pid| Ok((pid, cloexec_pipe()?)));
    let ((pid_read, pid_write), (go_read, go_write)) = match pipes {
        Ok(pipes) => pipes,
        Err(e) => return fail(format!("cannot create a pipe: {e}")),
    };
    let (pr, gw) = (pid_read.as_raw_fd(), go_write.as_raw_fd());
    let (pw, gr) = (pid_write.as_raw_fd(), go_read.as_raw_fd());
    let (cpu, fsize) = (cpu_limit_secs(plan.caps.cpu_time), plan.caps.scratch_bytes);
    // SAFETY: the closure runs between fork and exec and uses only async-signal-safe calls
    // (`close`, `syscall`, `setsid`, `getrlimit`, `setrlimit`, `getpid`, `write`, `read`); it allocates
    // nothing and captures plain integers.
    unsafe {
        cmd.pre_exec(move || {
            libc::close(pr);
            libc::close(gw);
            // Descriptors this process holds beyond stdio must not reach the project; best effort
            // (kernels before 5.11 lack it).
            #[cfg(target_os = "linux")]
            libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                4u32, /* CLOSE_RANGE_CLOEXEC */
            );
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            macro_rules! limit {
                ($resource:expr, $soft:expr, $hard:expr) => {{
                    let mut current: libc::rlimit = std::mem::zeroed();
                    if libc::getrlimit($resource, &mut current) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let hard = ($hard).min(current.rlim_max);
                    let new = libc::rlimit {
                        rlim_cur: ($soft).min(hard),
                        rlim_max: hard,
                    };
                    if libc::setrlimit($resource, &new) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }};
            }
            limit!(libc::RLIMIT_CPU, cpu, cpu.saturating_add(1));
            limit!(libc::RLIMIT_FSIZE, fsize, fsize);
            limit!(libc::RLIMIT_NOFILE, NOFILE, NOFILE);
            // 1, not 0: a piped `core_pattern` ignores the limit but for 1, at which the kernel
            // writes nothing.
            limit!(libc::RLIMIT_CORE, 1, 1);
            let pid = libc::getpid().to_ne_bytes();
            if libc::write(pw, pid.as_ptr().cast(), pid.len()) != pid.len() as isize {
                return Err(io::Error::last_os_error());
            }
            let mut byte = 0u8;
            loop {
                match libc::read(gr, (&raw mut byte).cast(), 1) {
                    1 => return Ok(()),
                    0 => return Err(io::ErrorKind::BrokenPipe.into()),
                    _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
                    _ => return Err(io::Error::last_os_error()),
                }
            }
        });
    }
    let handshake_thread = {
        let (observer, proc_root) = (ctx.observer.clone(), ctx.proc_root.clone());
        std::thread::spawn(move || handshake(pid_read, go_write, &proc_root, observer.as_deref()))
    };
    audit::record("project", argv);
    let spawned = cmd.spawn();
    // The parent's copies close now: if the fork failed the thread sees EOF instead of hanging.
    drop((pid_write, go_read));
    drop(spawning);
    let root = match handshake_thread.join() {
        Ok(root) => root,
        Err(panic) => std::panic::resume_unwind(panic),
    };
    let (mut child, root) = match (spawned, root) {
        (Ok(child), Ok(root)) => (child, root),
        (Ok(mut child), Err(_)) => {
            let _ = child.kill();
            let _ = child.wait();
            return fail("the child never reported its pid".into());
        }
        (Err(_), Err(Failure::Unobservable(reason))) => {
            return Done::new(Termination::BudgetUnobservable(reason), work.clone());
        }
        (Err(_), Err(Failure::Journal(e))) => return fail(format!("{JOURNAL_FAILED}: {e}")),
        (Err(e), _) => return fail(format!("cannot start {}: {e}", argv[0])),
    };
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    active.note_root(root.starttime);
    let mut live = Live::new(&child, root, &ctx.proc_root, ctx.observer.as_deref());
    live.swarm.before.clone_from(&active.before);
    let drains = match (stdout, stderr) {
        (Some(out), Some(err)) => Drain::start(out, plan.caps.stdout)
            .and_then(|o| Drain::start(err, plan.caps.stderr).map(|e| (o, e))),
        _ => Err(io::Error::other("the child has no output pipes")),
    };
    // On failure `live` drops here and kills the tree.
    let drains = match drains {
        Ok(drains) => drains,
        Err(e) => return fail(format!("cannot read the child's output: {e}")),
    };
    let began = Instant::now();
    let (mut next_tick, mut tick) = (began + POLL, 0u64);
    // A polled cap found at a tick is acted on at the next check, after wall time, cancel and the
    // output caps: what the user or the clock decided outranks what the poll measured.
    let mut over = None;
    let stop = loop {
        if live.root_gone() {
            // A breach already measured counts even though the root left before it was acted on.
            break over;
        }
        if began.elapsed() >= plan.caps.wall_time {
            break Some(Stop::Wall);
        }
        if (ctx.cancel)() {
            break Some(Stop::Cancel);
        }
        if drains.0.exceeded() {
            break Some(Stop::Cap(Cap::Stdout));
        }
        if drains.1.exceeded() {
            break Some(Stop::Cap(Cap::Stderr));
        }
        if over.is_some() {
            break over;
        }
        // Ticks follow the clock from the start, not the observers' speed.
        if Instant::now() >= next_tick {
            (next_tick, tick) = (next_tick + POLL, tick + 1);
            if let Err(e) = live.swarm.scan() {
                let path = ctx.proc_root.display();
                break Some(Stop::Unobservable(format!("cannot read {path}: {e}")));
            }
            if let Some(observer) = live.swarm.observer {
                observer.on_poll(tick);
            }
            if POLLED {
                over = polled_cap(&live.swarm, scratch, &plan.caps);
            }
            // A measured breach outranks what could not be measured.
            if over.is_none()
                && let Some(pid) = live.swarm.unreadable
            {
                break Some(Stop::Unobservable(unreadable(ctx, pid)));
            }
        }
        std::thread::sleep(SLICE);
    };
    live.kill_tree(matches!(stop, Some(Stop::Wall | Stop::Cancel)));
    let survivors: Vec<String> = live.survivors().into_iter().map(still_running).collect();
    let termination = match stop {
        None => {
            // The tree is dead: open what the child shut so the walks below can read it.
            if POLLED {
                scratch.open_up();
            }
            let fsize_hit = || {
                let limit = plan.caps.scratch_bytes;
                let usage = scratch.usage_within(u64::MAX, plan.caps.scratch_files);
                usage.largest >= limit
            };
            let cpu = Cpu {
                root: live.root_ticks.map(ticks_to_duration),
                peak: live.swarm.peak_bound(),
                waited: live.root_child_ticks.map(ticks_to_duration),
                max_gap: live.swarm.max_gap,
            };
            let ended = finish(live.status, &cpu, plan.caps.cpu_time, fsize_hit);
            // A child that filled the scratch and left before the next poll, or hid it in a
            // directory it shut, is over the cap too; a scratch the final walk cannot read
            // leaves the caps unchecked.
            if POLLED && matches!(ended, Termination::Exited(_) | Termination::Signaled(_)) {
                match final_scratch_cap(scratch, &plan.caps) {
                    Ok(Some(Stop::Cap(cap))) => Termination::CapExceeded(cap),
                    Ok(Some(Stop::Unobservable(why))) | Err(why) => {
                        Termination::BudgetUnobservable(why)
                    }
                    Ok(_) => ended,
                }
            } else {
                ended
            }
        }
        Some(Stop::Wall) => Termination::Timeout,
        Some(Stop::Cancel) => Termination::Cancelled,
        Some(Stop::Cap(cap)) => Termination::CapExceeded(cap),
        Some(Stop::Unobservable(reason)) => Termination::BudgetUnobservable(reason),
    };
    let mut done = Done::new(termination, work.clone());
    done.leftover = (!survivors.is_empty()).then(|| survivors.join("; "));
    let (out_over, err_over);
    active.sweep_if_last();
    let end = Instant::now() + Duration::from_secs(2);
    let (out_whole, err_whole);
    (done.stdout, out_over, out_whole) = drains.0.finish(end);
    (done.stderr, err_over, err_whole) = drains.1.finish(end);
    // The root can leave before the loop sees an overflow: the drains have the last word.
    if (out_over || err_over)
        && matches!(
            done.termination,
            Termination::Exited(_) | Termination::Signaled(_)
        )
    {
        let cap = if out_over { Cap::Stdout } else { Cap::Stderr };
        done.termination = Termination::CapExceeded(cap);
    }
    // A run that ended by itself passes only when it was measured and its output read whole.
    if matches!(
        done.termination,
        Termination::Exited(_) | Termination::Signaled(_)
    ) {
        if let Some(pid) = live.swarm.unreadable {
            done.termination = Termination::BudgetUnobservable(unreadable(ctx, pid));
        } else if !(out_whole && err_whole) {
            done.termination = Termination::BudgetUnobservable(CUT.into());
        }
    }
    done
}

fn unreadable(ctx: &Context, pid: u32) -> String {
    format!("cannot read {}/{pid}/stat", ctx.proc_root.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Arg, Caps, PlanKind, RunnerMapping, Tier};
    use std::process::Command;

    const CASE: &str = "BH_LOCAL_CASE";

    fn plan(argv: &[&str]) -> Plan {
        Plan {
            kind: PlanKind::Run,
            tier: Tier::TrustedLocal,
            mapping: RunnerMapping {
                id: "probe".into(),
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

    /// Runs the test `name` again in a child test process with a temp HOME and temp dir; the case
    /// branch of that test does the real work. A runner never shares a process with other
    /// children of the test harness this way, and the spawn log path is set only in the child.
    fn reexec(name: &str, log: Option<&Path>) -> String {
        let home = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([name, "--exact", "--nocapture"])
            .env(CASE, "1")
            .env("HOME", home.path())
            .env("BLINDHUNK_HOME", home.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("TMPDIR", home.path());
        if let Some(log) = log {
            cmd.env("BLINDHUNK_TEST_SPAWN_LOG", log);
        }
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
        text
    }

    /// The runner's only spawn is `/bin/echo`, so the spawn log must hold exactly that argv, once
    /// per spawn.
    #[test]
    fn spawn_log_records_project_argv() {
        if std::env::var_os(CASE).is_some() {
            for _ in 0..2 {
                run(&plan(&["/bin/echo", "hi"]), &Context::default());
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("spawn.log");
        reexec("local::tests::spawn_log_records_project_argv", Some(&log));
        assert_eq!(
            std::fs::read_to_string(&log).unwrap_or_default(),
            "project /bin/echo hi\nproject /bin/echo hi\n"
        );
    }

    #[cfg(target_os = "linux")]
    fn running(needle: &str) -> Vec<u32> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
            let zombie = procfs::read_stat(Path::new("/proc"), pid).is_none_or(|s| s.state == 'Z');
            if !zombie
                && String::from_utf8_lossy(&cmdline)
                    .replace('\0', " ")
                    .contains(needle)
            {
                found.push(pid);
            }
        }
        found
    }

    /// A setsid child that exits before any poll leaves an orphan in a session no run tracked.
    /// When the last run ends it is swept; a child started before the run is left alone.
    #[cfg(target_os = "linux")]
    #[test]
    fn last_out_sweep_kills_an_unseen_setsid_orphan() {
        if std::env::var_os(CASE).is_some() {
            let base = 1_000_000 + std::process::id();
            let mut bystander = Command::new("/bin/sleep");
            bystander.arg(format!("{base}.2"));
            // A holder of this process's pipes would hang the parent when an assert fails.
            bystander.stdout(Stdio::null()).stderr(Stdio::null());
            // SAFETY: `setsid` is async-signal-safe and the closure does nothing else.
            unsafe {
                std::os::unix::process::CommandExt::pre_exec(
                    &mut bystander,
                    || match libc::setsid() {
                        -1 => Err(io::Error::last_os_error()),
                        _ => Ok(()),
                    },
                );
            }
            let mut bystander = bystander.spawn().unwrap();
            // Start times tick every 10 ms: the run must start in a later tick.
            std::thread::sleep(Duration::from_millis(50));
            let script = format!("setsid -w sh -c 'sleep {base}.1 &'; echo ok");
            let done = run(&plan(&["/bin/sh", "-c", &script]), &Context::default());
            let spared = bystander.try_wait().unwrap().is_none();
            bystander.kill().unwrap();
            bystander.wait().unwrap();
            assert_eq!(done.termination, Termination::Exited(0));
            assert_eq!(
                running(&format!("{base}.1")),
                Vec::<u32>::new(),
                "the orphan survived"
            );
            assert!(spared, "the bystander was killed");
            return;
        }
        reexec(
            "local::tests::last_out_sweep_kills_an_unseen_setsid_orphan",
            None,
        );
    }

    /// DEC-042: a tracked process is kept and counted, even one listed as unreadable before.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_tracked_process_that_cannot_be_read_is_never_dropped() {
        let proc_root = tempfile::tempdir().unwrap();
        std::fs::create_dir(proc_root.path().join("4000000")).unwrap();
        std::fs::write(proc_root.path().join("4000000/stat"), "no record").unwrap();
        let id = Identity {
            pid: 4_000_000,
            starttime: 1,
            pgid: 4_000_000,
            session: 4_000_000,
        };
        let mut swarm = Swarm::new(proc_root.path(), vec![id], 0, None);
        swarm.before = procfs::list_all(proc_root.path()).unwrap().1;
        swarm.scan().unwrap();
        assert_eq!(swarm.unreadable, Some(4_000_000));
        assert_eq!(swarm.tracked.len(), 1);
    }

    /// DEC-046: a stray that the last sweep cannot end is named, not dropped.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stray_that_survives_the_sweep_is_reported() {
        const NAME: &str = "local::tests::a_stray_that_survives_the_sweep_is_reported";
        if std::env::var_os(CASE).is_none() {
            reexec(NAME, None);
            return;
        }
        // A record that stays, of a pid no process can have: what a kill that does not take
        // looks like.
        struct Stray(PathBuf);
        impl RunObserver for Stray {
            fn on_root(&self, pid: u32, _: u64, _: u32) -> io::Result<()> {
                let fake = self.0.join("fake");
                std::fs::create_dir_all(fake.join("4200000"))?;
                let me = std::process::id();
                let record = format!(
                    "4200000 (stray) S {me} 1 1 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0 999999999999 0 0\n"
                );
                std::fs::write(fake.join("4200000/stat"), record)?;
                std::os::unix::fs::symlink(format!("/proc/{pid}"), fake.join(pid.to_string()))?;
                std::os::unix::fs::symlink(&fake, self.0.join("next"))?;
                std::fs::rename(self.0.join("next"), self.0.join("proc"))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/proc", dir.path().join("proc")).unwrap();
        let ctx = Context {
            proc_root: dir.path().join("proc"),
            observer: Some(std::sync::Arc::new(Stray(dir.path().into()))),
            ..Context::default()
        };
        let done = run(&plan(&["/bin/sh", "-c", "sleep 0.3"]), &ctx);
        let risks = &done.execution.residual_risks;
        let left = "left behind: process 4200000 ";
        assert!(risks.iter().any(|r| r.starts_with(left)), "{risks:?}");
    }
}
