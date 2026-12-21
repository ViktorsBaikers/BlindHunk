//! Trusted-local backend: a private scratch copy, the sanitized environment, an own session, a
//! subreaper `/proc` walk that tracks and kills every descendant, and cleanup on every path.
//!
//! Contract for in-process spawners: while a run is active, nothing else in this process may
//! start a child that calls `setsid`. A `setsid` child of this process that starts mid-run sits
//! in a session of its own, which is exactly how an orphan of a run looks, so the last-out sweep
//! kills it. Children in this process's own session are never touched.

pub mod procfs;

use crate::audit;
use crate::env::child_env;
use crate::outcome::{
    Artifact, Backend, Cap, CapRecord, CapStatus, Execution, RunObserver, RunResult, Skipped,
    Start, TRUSTED_LOCAL_NOTE, TRUSTED_LOCAL_RISKS, Termination,
};
use crate::plan::{Arg, Context, Plan};
use crate::scratch::{self, Mode, Scratch};
use procfs::{Adopt, Identity};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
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
}

impl Active {
    fn begin(proc_root: &Path) -> Self {
        batch().count += 1;
        Self {
            proc_root: proc_root.to_path_buf(),
        }
    }

    fn note_root(&self, starttime: u64) {
        let mut batch = batch();
        batch.since = batch.since.min(starttime);
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        let mut batch = batch();
        batch.count -= 1;
        if batch.count == 0 {
            let since = std::mem::replace(&mut batch.since, u64::MAX);
            if cfg!(target_os = "linux") && since != u64::MAX {
                sweep_strays(&self.proc_root, since);
            }
        }
    }
}

fn my_session() -> u32 {
    // SAFETY: `getsid(0)` reads this process's session id.
    unsafe { libc::getsid(0) as u32 }
}

/// Kills what a finished batch left behind in a session no run tracked, such as an orphan of a
/// `setsid` child that exited before it was ever seen. Only children of this process that
/// started during the batch qualify.
fn sweep_strays(proc_root: &Path, since: u64) {
    let Ok(table) = procfs::list(proc_root) else {
        return;
    };
    let strays = procfs::strays(&table, std::process::id(), my_session(), since);
    if strays.is_empty() {
        return;
    }
    let mut swarm = Swarm {
        proc_root,
        tracked: strays,
        keep: 0,
        observer: None,
        peak_ticks: 0,
        last_scan: Instant::now(),
        max_gap: Duration::ZERO,
    };
    swarm.stop_sweep(None);
    swarm.signal(libc::SIGKILL);
    swarm.wait_dead();
    swarm.reap();
}

struct Done {
    termination: Termination,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    artifacts: Vec<Artifact>,
    refused_artifacts: Vec<Skipped>,
    skipped_inputs: Vec<Skipped>,
    work_path: PathBuf,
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
        }
    }

    fn error(msg: String, work_path: PathBuf) -> Self {
        Self::new(Termination::Error(msg), work_path)
    }
}

/// Limits are in milliseconds for time caps.
fn cap_records(plan: &Plan) -> Vec<CapRecord> {
    let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
    let enforced = |cap, limit| CapRecord {
        cap,
        limit,
        status: CapStatus::Enforced,
    };
    let caps = &plan.caps;
    vec![
        enforced(Cap::WallTime, ms(caps.wall_time)),
        enforced(Cap::Stdout, caps.stdout),
        enforced(Cap::Stderr, caps.stderr),
        enforced(Cap::CpuTime, ms(caps.cpu_time)),
    ]
}

/// Runs `plan` to the end and cleans up on every path. See the module docs: no other code in this
/// process may spawn a `setsid` child while a run is active.
pub fn run(plan: &Plan, ctx: &Context) -> RunResult {
    let started = Instant::now();
    let done = go(plan, ctx);
    // Scratch, processes and the active count are gone by now; only then is the run over.
    if let Some(observer) = &ctx.observer {
        observer.on_end();
    }
    RunResult {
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
    }
}

fn go(plan: &Plan, ctx: &Context) -> Done {
    let active = Active::begin(&ctx.proc_root);
    let scratch = match Scratch::create(&ctx.temp_root, Mode::Private) {
        Ok(scratch) => scratch,
        Err(e) => {
            let msg = format!(
                "cannot create scratch under {}: {e}",
                ctx.temp_root.display()
            );
            return Done::error(msg, PathBuf::new());
        }
    };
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
    };
    if let Some(Err(e)) = ctx.observer.as_ref().map(|o| o.on_start(&start)) {
        return fail(format!("cannot journal the run: {e}"));
    }
    let skipped_inputs = scratch.import(&plan.inputs);
    let mut argv = Vec::new();
    for arg in &plan.argv {
        match arg {
            Arg::Lit(text) => argv.push(text.clone()),
            Arg::Work { prefix, rel } if scratch::clean_rel(Path::new(rel)) => {
                argv.push(format!("{prefix}{}/{rel}", work.display()));
            }
            Arg::Work { .. } | Arg::FromTool(_) => {
                return fail("argv holds a path outside the work directory or tool output".into());
            }
        }
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(scratch.path().join(&cwd))
        .env_clear()
        .envs(child_env(&plan.env, scratch.path()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut done = supervise(plan, ctx, cmd, &argv, &work, &active);
    if matches!(
        done.termination,
        Termination::Exited(_) | Termination::Signaled(_)
    ) {
        let (artifacts, refused) = scratch.collect(&plan.artifacts, &plan.caps);
        (done.artifacts, done.refused_artifacts) = (artifacts, refused);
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
/// Bounded reader: keeps at most `cap` bytes and flags the first byte beyond it.
struct Drain {
    buf: Arc<Mutex<Vec<u8>>>,
    exceeded: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl Drain {
    fn start(mut pipe: impl Read + Send + 'static, cap: u64) -> io::Result<Self> {
        let buf: Arc<Mutex<Vec<u8>>> = Arc::default();
        let exceeded: Arc<AtomicBool> = Arc::default();
        let (b, e) = (buf.clone(), exceeded.clone());
        let handle = std::thread::Builder::new().spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                let n = match pipe.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return,
                };
                let mut buf = b.lock().unwrap_or_else(PoisonError::into_inner);
                let room = usize::try_from(cap)
                    .unwrap_or(usize::MAX)
                    .saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..n.min(room)]);
                if n > room {
                    e.store(true, Ordering::SeqCst);
                }
            }
        })?;
        Ok(Self {
            buf,
            exceeded,
            handle,
        })
    }

    /// Waits a bounded time for EOF (the tree is dead, so it comes at once), then takes what was read.
    fn finish(self) -> Vec<u8> {
        for _ in 0..200 {
            if self.handle.is_finished() {
                break;
            }
            std::thread::sleep(SLICE);
        }
        std::mem::take(&mut *self.buf.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// The identities of one tree of processes and the means to signal and reap them.
struct Swarm<'a> {
    proc_root: &'a Path,
    tracked: Vec<Identity>,
    /// The leading identities that are never pruned (the root of a run).
    keep: usize,
    observer: Option<&'a dyn RunObserver>,
    /// The most CPU time, in clock ticks, any single tracked process was seen to have used.
    peak_ticks: u64,
    /// When the swarm was last scanned, and the longest gap between two scans: a process can
    /// use no more CPU unseen than the time that passed between the scans that saw it.
    last_scan: Instant,
    max_gap: Duration,
}

impl Swarm<'_> {
    /// Adds every new descendant and every orphan of a tracked session, reports each to the
    /// observer, drops identities that no longer exist, and notes the busiest process. Returns
    /// how many identities were new.
    fn scan(&mut self) -> io::Result<usize> {
        if !cfg!(target_os = "linux") {
            return Ok(0);
        }
        let table = procfs::list(self.proc_root)?;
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
        let mut index = 0;
        self.tracked.retain(|id| {
            index += 1;
            index <= self.keep || present.contains_key(&(id.pid, id.starttime))
        });
        let new = found.len();
        for id in found {
            if let Some(observer) = self.observer {
                observer.on_proc(id.pid, id.starttime, id.pgid);
            }
            self.tracked.push(id);
        }
        for id in &self.tracked {
            if let Some(ticks) = present.get(&(id.pid, id.starttime)) {
                self.peak_ticks = self.peak_ticks.max(*ticks);
            }
        }
        Ok(new)
    }

    /// The most CPU any single process can have used: what was seen, plus what it could have
    /// used since it was last seen.
    fn peak_bound(&self) -> Duration {
        let ticks = procfs::clock_ticks_per_second();
        Duration::from_secs_f64(self.peak_ticks as f64 / ticks as f64)
            .saturating_add(self.max_gap.max(POLL))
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
            swarm: Swarm {
                proc_root,
                tracked: vec![root],
                keep: 1,
                observer,
                peak_ticks: 0,
                last_scan: Instant::now(),
                max_gap: Duration::ZERO,
            },
            done: false,
        }
    }

    fn root_gone(&mut self) -> bool {
        if self.ended {
            return true;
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

/// A root ended by `RLIMIT_CPU` dies of SIGXCPU, or of SIGKILL at the hard limit when it ignores
/// SIGXCPU; a shell reports a child's death by either as exit code 128 + the signal. The
/// ambiguous endings count only when a single process can have reached the cap (`peak_bound`):
/// RLIMIT_CPU is per process, so a subtree that is busy only in total proves nothing.
fn finish(status: Option<ExitStatus>, peak_bound: Duration, cap: Duration) -> Termination {
    let Some(status) = status else {
        return Termination::Error("the root's exit status was lost".into());
    };
    let at_limit = peak_bound >= cap;
    match (status.code(), status.signal()) {
        (_, Some(libc::SIGXCPU)) => Termination::CapExceeded(Cap::CpuTime),
        (_, Some(libc::SIGKILL)) | (Some(137 | 152), _) if at_limit => {
            Termination::CapExceeded(Cap::CpuTime)
        }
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
    work: &Path,
    active: &Active,
) -> Done {
    let fail = |msg: String| Done::error(msg, work.to_path_buf());
    if !become_subreaper() {
        return fail("cannot become a child subreaper".into());
    }
    let spawning = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    let (pid_read, pid_write) = match cloexec_pipe() {
        Ok(pipe) => pipe,
        Err(e) => return fail(format!("cannot create a pipe: {e}")),
    };
    let (go_read, go_write) = match cloexec_pipe() {
        Ok(pipe) => pipe,
        Err(e) => return fail(format!("cannot create a pipe: {e}")),
    };
    let (pr, gw) = (pid_read.as_raw_fd(), go_write.as_raw_fd());
    let (pw, gr) = (pid_write.as_raw_fd(), go_read.as_raw_fd());
    let cpu_time = plan.caps.cpu_time;
    let secs = cpu_time
        .as_secs()
        .saturating_add(u64::from(cpu_time.subsec_nanos() > 0));
    let (cpu, fsize) = (secs.max(1), plan.caps.scratch_bytes);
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
            limit!(libc::RLIMIT_CORE, 0, 0);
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
            return Done::new(Termination::BudgetUnobservable(reason), work.to_path_buf());
        }
        (Err(_), Err(Failure::Journal(e))) => return fail(format!("cannot journal the run: {e}")),
        (Err(e), _) => return fail(format!("cannot start {}: {e}", argv[0])),
    };
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    active.note_root(root.starttime);
    let mut live = Live::new(&child, root, &ctx.proc_root, ctx.observer.as_deref());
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
    let stop = loop {
        if live.root_gone() {
            break None;
        }
        if began.elapsed() >= plan.caps.wall_time {
            break Some(Stop::Wall);
        }
        if (ctx.cancel)() {
            break Some(Stop::Cancel);
        }
        if drains.0.exceeded.load(Ordering::SeqCst) {
            break Some(Stop::Cap(Cap::Stdout));
        }
        if drains.1.exceeded.load(Ordering::SeqCst) {
            break Some(Stop::Cap(Cap::Stderr));
        }
        // Ticks follow the clock from the start, not the observers' speed.
        if Instant::now() >= next_tick {
            (next_tick, tick) = (next_tick + POLL, tick + 1);
            if cfg!(target_os = "linux")
                && let Err(e) = live.swarm.scan()
            {
                let path = ctx.proc_root.display();
                break Some(Stop::Unobservable(format!("cannot read {path}: {e}")));
            }
            if let Some(observer) = live.swarm.observer {
                observer.on_poll(tick);
            }
        }
        std::thread::sleep(SLICE);
    };
    live.kill_tree(matches!(stop, Some(Stop::Wall | Stop::Cancel)));
    let termination = match stop {
        None => finish(live.status, live.swarm.peak_bound(), plan.caps.cpu_time),
        Some(Stop::Wall) => Termination::Timeout,
        Some(Stop::Cancel) => Termination::Cancelled,
        Some(Stop::Cap(cap)) => Termination::CapExceeded(cap),
        Some(Stop::Unobservable(reason)) => Termination::BudgetUnobservable(reason),
    };
    let mut done = Done::new(termination, work.to_path_buf());
    (done.stdout, done.stderr) = (drains.0.finish(), drains.1.finish());
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Caps, PlanKind, RunnerMapping, Tier};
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
            assert_eq!(done.termination, Termination::Exited(0));
            assert_eq!(
                running(&format!("{base}.1")),
                Vec::<u32>::new(),
                "the orphan survived"
            );
            assert!(
                bystander.try_wait().unwrap().is_none(),
                "the bystander was killed"
            );
            bystander.kill().unwrap();
            bystander.wait().unwrap();
            return;
        }
        reexec(
            "local::tests::last_out_sweep_kills_an_unseen_setsid_orphan",
            None,
        );
    }
}
