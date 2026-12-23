#![cfg(target_os = "linux")]
//! Isolated caps against a real daemon: the container carries every limit, a breach is attributed
//! from evidence, and a source that cannot be read is `BudgetUnobservable`.

mod support;

use blindhunk_runner::oci::images::{BUSYBOX, PYTHON};
use blindhunk_runner::outcome::{
    Cap, CapRecord, CapStatus, RunObserver, RunResult, Start, Termination,
};
use blindhunk_runner::plan::{Arg, Context, ImageRef, Plan, Tier};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::{
    LATE, Labelled, docker, docker_gate, execute, remove_container, tolerated, watchdog,
};

/// The wall cap of a run that is meant to reach it.
const WALL: Duration = Duration::from_secs(3);
/// The wall cap of every other run: it only ends a hang.
const HANG: Duration = Duration::from_secs(60);

fn iso(script: &str) -> Plan {
    let mut plan = support::sh(script);
    plan.tier = Tier::Isolated;
    plan.mapping.image = Some(ImageRef(BUSYBOX.reference.into()));
    plan.argv[0] = Arg::Lit("/bin/sh".into());
    plan.caps.wall_time = HANG;
    plan.caps.memory = 64 << 20;
    plan.caps.processes = 16;
    plan.caps.scratch_bytes = 1 << 20;
    plan.caps.scratch_files = 100;
    plan
}

struct Env {
    tmp: tempfile::TempDir,
    runs: u32,
    tag: &'static str,
}

impl Env {
    fn new(tag: &'static str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("temp")).unwrap();
        Self { tmp, runs: 0, tag }
    }

    fn ctx(&mut self) -> Context {
        self.runs += 1;
        let mut ctx = support::context(&self.tmp.path().join("temp"), Vec::new());
        ctx.docker = Context::default().docker;
        ctx.docker.program = self.wrapper(&format!("plain{}", self.runs), "").0;
        ctx.cgroup_root = "/sys/fs/cgroup".into();
        ctx.run_id = format!("t{}-{}{}", std::process::id(), self.tag, self.runs);
        ctx
    }

    /// A docker program that logs each argv, runs `before`, then the real docker.
    fn wrapper(&self, name: &str, before: &str) -> (PathBuf, PathBuf) {
        let dir = self.tmp.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        let (program, log) = (dir.join("docker"), dir.join("log"));
        // `plan` is touched as the run's own program is started, `found` as each call that can find
        // a cap after its end is: `df` and the collection's `tar`.
        let body = format!(
            "echo \"$*\" >> '{}'\ncase \"$*\" in *'/env -i '*) : > '{}';; *'/bin/df '*|*'/bin/tar '*) : > '{}';; esac\n{before}\nexec docker \"$@\"",
            log.display(),
            dir.join("plan").display(),
            dir.join("found").display()
        );
        support::script(&program, &body);
        (program, log)
    }
}

/// Runs the plan and checks what every run must leave: no scratch, and no container unless the
/// run says its cleanup deadline cut the removal. A run that a cap or a cancel stopped, or whose
/// budget could not be read, also ends within its wall cap plus 5 s of the program's start
/// (AC-008); one that exits is not timed.
fn run(plan: &Plan, ctx: &Context) -> RunResult {
    let (r, took, _) = timed(plan, ctx);
    let wall = if plan.caps.wall_time == HANG {
        WALL
    } else {
        plan.caps.wall_time
    };
    if matches!(
        r.termination,
        Termination::Timeout
            | Termination::Cancelled
            | Termination::CapExceeded(_)
            | Termination::BudgetUnobservable(_)
    ) {
        assert!(
            took <= wall + Duration::from_secs(5),
            "{took:?}: {:?}",
            r.termination
        );
    }
    r
}

/// `run` without the wall bound. The first time is from the program's start, where the caps begin,
/// so a slow container setup does not count. The second is from the start of the last `df` or `tar`
/// call, and `None` without one.
fn timed(plan: &Plan, ctx: &Context) -> (RunResult, Duration, Option<Duration>) {
    let started = Instant::now();
    let r = execute(plan, ctx);
    let elapsed = started.elapsed();
    let since = |mark| {
        std::fs::metadata(ctx.docker.program.with_file_name(mark))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
    };
    let (took, found) = (since("plan").unwrap_or(elapsed), since("found"));
    println!(
        "{}: ended in {} ms as {:?}",
        ctx.run_id,
        elapsed.as_millis(),
        r.termination
    );
    let filter = format!("label=blindhunk.run={}", ctx.run_id);
    let left = docker(&["ps", "-aq", "--filter", &filter]);
    if !left.is_empty() {
        // Only a run that says its deadline cut the cleanup may leave its container.
        let risks = &r.execution.residual_risks;
        let name = format!("bh-{}", ctx.run_id);
        let told = |r: &String| {
            r.starts_with("left behind: ")
                && r.contains(&name)
                && LATE.iter().any(|why| r.contains(why))
        };
        assert!(risks.iter().any(told), "container left: {risks:?}");
        for id in left.lines() {
            remove_container(id);
        }
    }
    assert!(
        std::fs::read_dir(&ctx.temp_root).unwrap().next().is_none(),
        "scratch left"
    );
    (r, took, found)
}

fn text(r: &RunResult) -> String {
    String::from_utf8_lossy(&r.stdout).into_owned() + &String::from_utf8_lossy(&r.stderr)
}

fn unobservable(r: &RunResult) -> &str {
    match &r.termination {
        Termination::BudgetUnobservable(why) => why,
        other => panic!("{other:?} {}", text(r)),
    }
}

/// Reads the live container's `cpu.stat` at each poll until it shows throttling.
#[derive(Default)]
struct Throttle {
    id: Mutex<String>,
    throttled: Mutex<u64>,
}

impl RunObserver for Throttle {
    fn on_container(&self, id: &str) {
        *self.id.lock().unwrap() = id.into();
    }
    fn on_poll(&self, _: u64) {
        if *self.throttled.lock().unwrap() > 0 {
            return;
        }
        let pid = docker(&[
            "inspect",
            "--format",
            "{{.State.Pid}}",
            &self.id.lock().unwrap(),
        ]);
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        let dir = cgroup.trim().strip_prefix("0::").unwrap();
        let stat = std::fs::read_to_string(format!("/sys/fs/cgroup{dir}/cpu.stat")).unwrap();
        let count = stat.lines().find_map(|l| l.strip_prefix("nr_throttled "));
        *self.throttled.lock().unwrap() = count.unwrap().parse().unwrap();
    }
}

#[test]
fn isolated_each_cap_ends_run_inconclusive() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("each");
    type Tweak = fn(&mut Plan);
    let none: Tweak = |_| {};
    let cases: [(&str, Tweak, Cap); 12] = [
        (
            "while :; do echo xxxxxxxx; done",
            |p| p.caps.stdout = 1000,
            Cap::Stdout,
        ),
        (
            "head -c 5000 /dev/zero >&2",
            |p| p.caps.stderr = 1000,
            Cap::Stderr,
        ),
        (
            "dd if=/dev/zero of=big bs=1k count=4096",
            none,
            Cap::ScratchBytes,
        ),
        (
            "i=0; while [ $i -lt 150 ]; do : > f$i; i=$((i+1)); done",
            none,
            Cap::ScratchFiles,
        ),
        // EDGE-003: a bounded fork loop, more than the cap allows.
        (
            "i=0; while [ $i -lt 40 ]; do sleep 30 >/dev/null 2>&1 & i=$((i+1)); done; wait",
            none,
            Cap::Processes,
        ),
        (
            "exec dd if=/dev/zero of=/dev/null bs=200M count=1",
            none,
            Cap::Memory,
        ),
        // A child is OOM-killed and the root still exits 0.
        (
            "dd if=/dev/zero of=/dev/null bs=200M count=1; exit 0",
            none,
            Cap::Memory,
        ),
        (
            "for f in a b c; do echo x > $f; done",
            |p| {
                p.caps.artifact_count = 2;
                p.artifacts = ["a", "b", "c"].map(PathBuf::from).to_vec();
            },
            Cap::ArtifactCount,
        ),
        (
            "echo 0123456789 > big; echo 1 > a",
            |p| {
                p.caps.artifact_bytes = 8;
                p.artifacts = ["a", "missing", "big"].map(PathBuf::from).to_vec();
            },
            Cap::ArtifactBytes,
        ),
        (
            "dd if=/dev/zero of=/dev/shm/big bs=1k count=4096",
            none,
            Cap::ScratchBytes,
        ),
        (
            "i=0; while [ $i -lt 150 ]; do : > /dev/shm/f$i; i=$((i+1)); done",
            none,
            Cap::ScratchFiles,
        ),
        // A breach wins over the plan's own failing exit.
        (
            "dd if=/dev/zero of=big bs=1k count=4096; exit 7",
            none,
            Cap::ScratchBytes,
        ),
    ];
    for (script, tweak, cap) in cases {
        let mut plan = iso(script);
        tweak(&mut plan);
        let (r, took, found) = timed(&plan, &env.ctx());
        // AC-008's 5 s. A cap that `df` or the collection finds after the program's end starts the
        // cleanup there (DEC-050). Without such a call they count from the program's start, which
        // is earlier: a cap that stops the program, or one the cgroup shows.
        let took = found.unwrap_or(took);
        assert!(took <= Duration::from_secs(5), "{script}: {took:?}");
        assert_eq!(
            r.termination,
            Termination::CapExceeded(cap),
            "{script}: {}",
            text(&r)
        );
        assert!(r.artifacts.is_empty(), "{script}: a capped run keeps none");
        if matches!(cap, Cap::ArtifactCount | Cap::ArtifactBytes) {
            assert_eq!(r.refused_artifacts.len(), 1, "{:?}", r.refused_artifacts);
        }
    }

    // Python's shared memory and semaphores live in the bounded `/dev/shm`.
    let mut shm = iso(
        "/usr/local/bin/python3 -c 'from multiprocessing import Lock, shared_memory\n\
         with Lock():\n m = shared_memory.SharedMemory(create=True, size=4096)\n\
         m.buf[0] = 1; m.close(); m.unlink()'",
    );
    shm.mapping.image = Some(ImageRef(PYTHON.reference.into()));
    let r = run(&shm, &env.ctx());
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));

    let mut long = iso("sleep 30");
    long.caps.wall_time = WALL;
    let r = run(&long, &env.ctx());
    assert_eq!(r.termination, Termination::Timeout);

    let mut spin = iso("for i in 1 2 3; do (while :; do :; done) & done; wait");
    spin.caps.cpu_rate = Some(1);
    spin.caps.wall_time = WALL;
    let throttle = Arc::new(Throttle::default());
    let mut ctx = env.ctx();
    ctx.observer = Some(throttle.clone());
    let r = run(&spin, &ctx);
    assert_eq!(r.termination, Termination::Timeout, "{}", text(&r));
    assert!(
        *throttle.throttled.lock().unwrap() > 0,
        "the spin was not throttled"
    );
    let rate = r
        .execution
        .caps
        .iter()
        .find(|c| c.cap == Cap::CpuRate)
        .unwrap();
    assert_eq!((rate.limit, rate.status), (1, CapStatus::Enforced));
}

#[test]
fn isolated_runs_under_their_limits_keep_their_exit() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("under");
    // Close to the byte, inode, memory and process limits, over none of them, then failing.
    let near = "dd if=/dev/zero of=big bs=1k count=1000\n\
         i=0; while [ $i -lt 80 ]; do : > f$i; i=$((i+1)); done\n\
         dd if=/dev/zero of=/dev/null bs=40M count=1\n\
         i=0; while [ $i -lt 8 ]; do sleep 1 & i=$((i+1)); done; wait\n\
         exit 1";
    let r = run(&iso(near), &env.ctx());
    assert_eq!(r.termination, Termination::Exited(1), "{}", text(&r));
    // `/dev/shm` holds what the recorded scratch limit says, past docker's 64 MiB default.
    let mut big = iso("dd if=/dev/zero of=/dev/shm/big bs=1M count=70");
    big.caps.scratch_bytes = 128 << 20;
    big.caps.memory = 256 << 20;
    let r = run(&big, &env.ctx());
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
}

#[test]
fn fill_then_delete_is_budget_unobservable() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("filled");
    for script in [
        "dd if=/dev/zero of=big bs=1k count=4096; rm big; exit 0",
        "dd if=/dev/zero of=big bs=1k count=4096; rm big; exit 1",
        "(i=0; while [ $i -lt 150 ]; do : > f$i; i=$((i+1)); done); rm f*; exit 0",
    ] {
        let r = run(&iso(script), &env.ctx());
        assert!(text(&r).contains("No space left on device"), "{}", text(&r));
        assert!(unobservable(&r).contains("No space left on device"));
    }
    // The same message on stdout counts.
    let r = run(
        &iso("dd if=/dev/zero of=big bs=1k count=4096 2>&1; rm big"),
        &env.ctx(),
    );
    assert!(r.stderr.is_empty(), "{}", text(&r));
    assert!(unobservable(&r).contains("No space left on device"));
}

#[test]
fn attribution_read_failure_is_budget_unobservable() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("unread");
    let gone = env.tmp.path().join("no-cgroup");
    for script in ["exit 0", "exit 1"] {
        let mut ctx = env.ctx();
        ctx.cgroup_root = gone.clone();
        let r = run(&iso(script), &ctx);
        let why = unobservable(&r);
        assert!(why.contains(gone.to_str().unwrap()), "{why}");
        assert!(
            why.contains("stat -f -c %T /sys/fs/cgroup must print cgroup2fs"),
            "{why}"
        );
        assert!(r.artifacts.is_empty());
    }
    // A `df` that fails, or prints something else, is no evidence either way.
    for (name, df) in [
        ("broken", "echo 'df broke' >&2; exit 1"),
        ("garbled", "echo garbage; exit 0"),
    ] {
        let mut ctx = env.ctx();
        let (program, log) =
            env.wrapper(name, &format!("case \"$*\" in *'/bin/df '*) {df};; esac"));
        ctx.docker.program = program;
        let r = run(&iso("exit 0"), &ctx);
        let why = unobservable(&r);
        assert!(
            why.contains("df -P /scratch /dev/shm") && !why.contains("cgroup"),
            "{why}"
        );
        assert!(
            why.contains(if name == "broken" {
                "df broke"
            } else {
                "malformed"
            }),
            "{why}"
        );
        // The reader is not the user the plan's leftover processes run as.
        let calls = std::fs::read_to_string(log).unwrap();
        let df = calls.lines().find(|l| l.contains("/bin/df ")).unwrap();
        assert!(df.starts_with("exec --user 65533:65533 "), "{df}");
    }
    // A container that is already gone is named as the cause, not the cgroup hierarchy.
    let r = run(&iso("kill 1; sleep 30"), &env.ctx());
    let why = unobservable(&r);
    assert!(
        why.contains("container stopped") && !why.contains("cgroup2fs"),
        "{why}"
    );
    // Timeout and cancel never attribute: the unreadable hierarchy is not even looked at.
    let (program, log) = env.wrapper("skip", "");
    let mut ctx = env.ctx();
    ctx.docker.program = program.clone();
    ctx.cgroup_root = gone.clone();
    let mut long = iso("sleep 30");
    long.caps.wall_time = WALL;
    let r = run(&long, &ctx);
    assert_eq!(r.termination, Termination::Timeout);

    struct Cancel(Arc<AtomicBool>, Arc<AtomicU64>);
    impl RunObserver for Cancel {
        fn on_poll(&self, tick: u64) {
            self.1.store(tick, Ordering::SeqCst);
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let ticks = Arc::new(AtomicU64::new(0));
    let flag = Arc::new(AtomicBool::new(false));
    let mut ctx = env.ctx();
    ctx.docker.program = program;
    ctx.cgroup_root = gone;
    ctx.observer = Some(Arc::new(Cancel(flag.clone(), ticks.clone())));
    ctx.cancel = Arc::new(move || flag.load(Ordering::SeqCst));
    let r = run(&iso("sleep 90"), &ctx);
    assert_eq!(r.termination, Termination::Cancelled);
    // No further tick: the run left at the cancel instead of sitting out the wall limit.
    assert_eq!(ticks.load(Ordering::SeqCst), 1);
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(!calls.contains("/bin/df"), "{calls}");
}

#[test]
fn isolated_cap_statuses_recorded() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("status");
    let r = run(&iso("true"), &env.ctx());
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
    let rec = |cap, limit, status| CapRecord { cap, limit, status };
    let on = CapStatus::Enforced;
    assert_eq!(
        r.execution.caps,
        [
            rec(Cap::WallTime, 60_000, on),
            rec(Cap::Stdout, 1 << 20, on),
            rec(Cap::Stderr, 1 << 20, on),
            rec(Cap::ScratchBytes, 1 << 20, on),
            rec(Cap::ScratchFiles, 100, on),
            rec(Cap::Memory, 64 << 20, on),
            rec(Cap::Processes, 16, on),
            rec(Cap::CpuTime, 60_000, CapStatus::NotEnforced),
            rec(Cap::CpuRate, 2, on),
            rec(Cap::ArtifactCount, 64, on),
            rec(Cap::ArtifactBytes, 256 << 20, on),
        ]
    );
    // A container that does not carry a recorded cap is refused before anything runs in it.
    let drop_flags = |flags: &str| {
        format!(
            "if [ \"$1\" = create ]; then skip=; for a do shift; \
             if [ -n \"$skip\" ]; then skip=; continue; fi; \
             case \"$a\" in {flags}) skip=1; continue;; esac; set -- \"$@\" \"$a\"; done; fi"
        )
    };
    let edit_tmpfs = |edit: &str| {
        format!(
            "if [ \"$1\" = create ]; then for a do shift; \
             case \"$a\" in /scratch:*) a=$(printf %s \"$a\" | sed '{edit}');; esac; \
             set -- \"$@\" \"$a\"; done; fi"
        )
    };
    // Drops the whole `--tmpfs /dev/shm:...` pair.
    let no_shm = "if [ \"$1\" = create ]; then for a do shift; case \"$a\" in \
         /dev/shm:*) n=$#; while [ $n -gt 1 ]; do set -- \"$@\" \"$1\"; shift; n=$((n-1)); done; \
         shift; continue;; esac; set -- \"$@\" \"$a\"; done; fi"
        .to_string();
    for (name, before, limit) in [
        ("pids", drop_flags("--pids-limit"), "processes"),
        ("memory", drop_flags("--memory|--memory-swap"), "memory"),
        ("swap", drop_flags("--memory-swap"), "swap accounting"),
        ("cpus", drop_flags("--cpus"), "cpu_rate"),
        ("size", edit_tmpfs("s/,size=[0-9]*//"), "scratch_bytes"),
        (
            "inodes",
            edit_tmpfs("s/,nr_inodes=[0-9]*//"),
            "scratch_files",
        ),
        ("shm", no_shm, "scratch_bytes"),
    ] {
        let (program, log) = env.wrapper(name, &before);
        let mut ctx = env.ctx();
        ctx.docker.program = program;
        let r = run(&iso("true"), &ctx);
        assert!(
            matches!(r.termination, Termination::Refused(_)),
            "{name}: {:?}",
            r.termination
        );
        let check = r.execution.capability_check.unwrap();
        let failed = check.checks.iter().find(|c| !c.ok).unwrap();
        assert_eq!(failed.name, "container", "{name}: {}", failed.detail);
        assert_remedy(&r.execution.refusals[0].remedy, limit);
        let calls = std::fs::read_to_string(log).unwrap();
        assert!(!calls.lines().any(|l| l.starts_with("start ")), "{calls}");
    }
    // A limit docker itself refuses is named too; any other create failure is the daemon's.
    let mut many = iso("true");
    many.caps.cpu_rate = Some(100_000);
    let r = run(&many, &env.ctx());
    assert_remedy(&r.execution.refusals[0].remedy, "cpu_rate");
    let mut ctx = env.ctx();
    ctx.docker.program = env
        .wrapper(
            "down",
            "case \"$1\" in create) echo 'daemon broke' >&2; exit 1;; esac",
        )
        .0;
    let r = run(&iso("true"), &ctx);
    // DEC-044: the version check passed, so Docker is running; the failing step is named.
    let remedy = &r.execution.refusals[0].remedy;
    let want =
        "the create step failed (\"exit 1: daemon broke\"); fix what Docker reports, then run ";
    assert!(remedy.starts_with(want), "{remedy}");
}

fn assert_remedy(remedy: &str, limit: &str) {
    assert!(
        remedy.contains(limit) && !remedy.contains("install or start Docker"),
        "{limit}: {remedy}"
    );
}

/// Two slow `df` calls share one deadline: neither alone would pass it.
#[test]
fn the_df_calls_share_one_deadline() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("deadline");
    let mut ctx = env.ctx();
    ctx.docker.program = env
        .wrapper("slow", "case \"$*\" in *'/bin/df '*) sleep 3;; esac")
        .0;
    // The product names the shared limit, which neither call alone would reach.
    let (r, took, _) = timed(&iso("true"), &ctx);
    // Its own allowance: the 5 s the `df` calls share, and AC-008's 5 s for the rest.
    assert!(took <= Duration::from_secs(10), "{took:?}");
    let shared = "the df calls ran past their shared 5 s";
    assert!(unobservable(&r).contains(shared), "{:?}", r.termination);
}

#[test]
fn a_cancel_during_df_cancels_the_run() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("dfcancel");
    let marker = env.tmp.path().join("in-df");
    let (program, log) = env.wrapper(
        "held",
        &format!(
            "case \"$*\" in *'/bin/df '*) : > '{}'; sleep 2;; esac",
            marker.display()
        ),
    );
    let mut ctx = env.ctx();
    ctx.docker.program = program;
    ctx.cancel = Arc::new(move || marker.exists());
    let r = run(&iso("true"), &ctx);
    assert_eq!(r.termination, Termination::Cancelled);
    let calls = std::fs::read_to_string(log).unwrap();
    assert_eq!(calls.matches("/bin/df ").count(), 1, "{calls}");
}

/// Holds the first poll until the plan's `docker exec` has exited, so the loop finds the plan
/// gone before it can see the overflow.
#[derive(Default)]
struct HoldFirstPoll {
    id: Mutex<String>,
    name: String,
}

impl RunObserver for HoldFirstPoll {
    fn on_container(&self, id: &str) {
        *self.id.lock().unwrap() = id.into();
    }
    fn on_poll(&self, tick: u64) {
        if tick != 1 {
            return;
        }
        docker(&["exec", &self.id.lock().unwrap(), "touch", "/scratch/go"]);
        // An exited, unreaped client has no command line left.
        while !support::survivors(&self.name).is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn output_over_its_cap_seen_only_after_the_exit_is_a_breach() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("late");
    for (redirect, cap) in [("", Cap::Stdout), (">&2", Cap::Stderr)] {
        let mut plan = iso(&format!(
            "until [ -e /scratch/go ]; do sleep 0.02; done; head -c 5000 /dev/zero {redirect}"
        ));
        (plan.caps.stdout, plan.caps.stderr) = (1000, 1000);
        plan.caps.wall_time = Duration::from_secs(10);
        let mut ctx = env.ctx();
        ctx.observer = Some(Arc::new(HoldFirstPoll {
            name: format!("bh-{}", ctx.run_id),
            ..HoldFirstPoll::default()
        }));
        let r = run(&plan, &ctx);
        assert_eq!(r.termination, Termination::CapExceeded(cap));
    }
}

/// An archive that runs past what was asked for is a breach only for the artifact's own bytes.
#[test]
fn only_the_artifacts_own_bytes_breach_the_artifact_cap() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("cut");
    for image in [&BUSYBOX, &PYTHON] {
        let mut collect = |script: &str, limit: u64, names: &[&str]| {
            let mut plan = iso(script);
            plan.mapping.image = Some(ImageRef(image.reference.into()));
            plan.caps.scratch_bytes = 8 << 20;
            plan.caps.artifact_bytes = limit;
            plan.artifacts = names.iter().map(PathBuf::from).collect();
            run(&plan, &env.ctx())
        };
        let refused = |r: &RunResult| -> Vec<(String, String)> {
            r.refused_artifacts
                .iter()
                .map(|s| (s.rel.display().to_string(), s.reason.clone()))
                .collect()
        };
        let sizes = |r: &RunResult| {
            r.artifacts
                .iter()
                .map(|a| a.bytes.len())
                .collect::<Vec<_>>()
        };

        let r = collect(
            "echo a > small; ln -s small link",
            1000,
            &["small", "missing", "link"],
        );
        assert_eq!(r.termination, Termination::Exited(0), "{}", image.reference);
        assert_eq!(sizes(&r), [2]);
        assert_eq!(refused(&r), [("link".into(), "symlink".into())]);

        let exact = "dd if=/dev/zero of=f bs=1024 count=1024";
        let r = collect(exact, 1 << 20, &["f"]);
        assert_eq!(r.termination, Termination::Exited(0), "{}", image.reference);
        assert_eq!(sizes(&r), [1 << 20]);

        let r = collect("dd if=/dev/zero of=d bs=1100 count=1000", 1 << 20, &["d/f"]);
        assert_eq!(r.termination, Termination::Exited(0), "{}", image.reference);
        let crossed = "path crosses a non-directory or symlink";
        assert_eq!(refused(&r), [("d/f".into(), crossed.into())]);

        for over in ["count=1024; echo >> f", "count=3000"] {
            let script = format!("dd if=/dev/zero of=f bs=1024 {over}");
            let r = collect(&script, 1 << 20, &["f"]);
            let cap = Termination::CapExceeded(Cap::ArtifactBytes);
            assert_eq!(r.termination, cap, "{}", image.reference);
            assert!(r.artifacts.is_empty());
        }
    }
}

/// `/proc` without the container's process: nothing shows it ever ran there, or stopped.
#[test]
fn a_proc_root_that_never_had_the_container_is_not_a_stopped_container() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("noproc");
    let proc_root = env.tmp.path().join("proc");
    let me = proc_root.join(std::process::id().to_string());
    std::fs::create_dir_all(&me).unwrap();
    std::fs::write(me.join("stat"), std::fs::read("/proc/self/stat").unwrap()).unwrap();
    // A mount table that hides nothing, so that the cgroup advice applies.
    std::fs::create_dir(proc_root.join("self")).unwrap();
    let table = "25 30 0:23 / /proc rw shared:12 - proc proc rw\n";
    std::fs::write(proc_root.join("self/mountinfo"), table).unwrap();
    let mut ctx = env.ctx();
    ctx.proc_root = proc_root.clone();
    let r = run(&iso("true"), &ctx);
    let why = unobservable(&r);
    assert!(
        why.contains(proc_root.to_str().unwrap()) && why.contains("cgroup2fs"),
        "{why}"
    );
}

#[derive(Default)]
struct Ends {
    starts: AtomicU64,
    ends: AtomicU64,
}

impl RunObserver for Ends {
    fn on_start(&self, _: &Start) -> std::io::Result<()> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn on_end(&self) {
        self.ends.fetch_add(1, Ordering::SeqCst);
    }
}

/// `on_end` retires the journal, so it must not follow a container that is still there.
#[test]
fn on_end_is_called_once_and_only_when_the_container_is_gone() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("ends");
    let broken = "case \"$1\" in rm) echo 'rm broke' >&2; exit 1;; esac";
    let no_start = "case \"$1\" in start) echo 'start refused' >&2; exit 1;; esac";
    let no_create = "case \"$1\" in create) echo 'create refused' >&2; exit 1;; esac";
    for (name, before, script, ends) in [
        ("exit", "", "true", 1),
        ("timeout", "", "sleep 30", 1),
        ("start", no_start, "true", 1),
        ("create", no_create, "true", 1),
        ("rm-exit", broken, "true", 0),
        ("rm-timeout", broken, "sleep 30", 0),
        ("rm-start", &format!("{no_start}\n{broken}"), "true", 0),
    ] {
        let mut ctx = env.ctx();
        ctx.docker.program = env.wrapper(name, before).0;
        // A removal cut short would hide the `on_end` call asserted here; nothing is timed.
        ctx.cancel_cleanup = Duration::from_secs(60);
        ctx.docker.limit = Duration::from_secs(300);
        let seen = Arc::new(Ends::default());
        ctx.observer = Some(seen.clone());
        let _cleanup = Labelled(ctx.run_id.clone());
        let mut plan = iso(script);
        if script == "sleep 30" {
            plan.caps.wall_time = WALL;
        }
        let r = execute(&plan, &ctx);
        let count = |n: &AtomicU64| n.load(Ordering::SeqCst);
        assert_eq!(
            (count(&seen.starts), count(&seen.ends)),
            (1, ends),
            "{name}: {:?}",
            r.termination
        );
    }
}

/// A sparse file costs the tmpfs nothing and `tar` gigabytes of zeros: collection stops at the cap.
#[test]
fn sparse_gigabyte_artifacts_stop_at_the_artifact_cap() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("sparse");
    for image in [&BUSYBOX, &PYTHON] {
        let mut collect = |script: &str, name: &str| {
            let mut plan = iso(script);
            plan.mapping.image = Some(ImageRef(image.reference.into()));
            plan.caps.artifact_bytes = 1 << 20;
            plan.artifacts = vec![name.into()];
            run(&plan, &env.ctx())
        };
        let r = collect("truncate -s 20G f", "f");
        let cap = Termination::CapExceeded(Cap::ArtifactBytes);
        assert_eq!(
            r.termination, cap,
            "{}: {:?}",
            image.reference, r.refused_artifacts
        );
        assert!(r.artifacts.is_empty());
        // As a parent it is a file in the way, not the artifact.
        let r = collect("truncate -s 20G d", "d/f");
        assert_eq!(r.termination, Termination::Exited(0), "{}", image.reference);
        let refused: Vec<&str> = r
            .refused_artifacts
            .iter()
            .map(|s| s.reason.as_str())
            .collect();
        assert_eq!(refused, ["path crosses a non-directory or symlink"]);
    }
}

#[test]
fn a_cancel_during_collection_cancels_the_run() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("collect");
    let marker = env.tmp.path().join("in-tar");
    let (program, log) = env.wrapper(
        "held",
        &format!(
            "case \"$*\" in *'/bin/tar '*) : > '{}'; sleep 2;; esac",
            marker.display()
        ),
    );
    let mut ctx = env.ctx();
    ctx.docker.program = program;
    ctx.cancel = Arc::new(move || marker.exists());
    let mut plan = iso("echo 1 > a; echo 2 > b; echo 3 > c");
    plan.artifacts = ["a", "b", "c"].map(PathBuf::from).to_vec();
    let r = run(&plan, &ctx);
    assert_eq!(r.termination, Termination::Cancelled);
    let left: Vec<&Path> = r
        .refused_artifacts
        .iter()
        .map(|s| s.rel.as_path())
        .collect();
    assert_eq!(left, ["a", "b", "c"].map(Path::new), "none goes missing");
    // The other two are never started.
    let calls = std::fs::read_to_string(log).unwrap();
    assert_eq!(calls.matches("/bin/tar ").count(), 1, "{calls}");
}

/// At the product's 4 s, a working Docker can finish the cleanup of a capped run. One clean end in
/// three runs: the claim is that cleanup can finish in time, not that a busy daemon never overruns.
#[test]
fn a_working_docker_cleans_up_a_capped_run_in_the_default_time() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("default");
    let clean = (1..=3).any(|attempt| {
        let mut plan = iso("while :; do echo xxxxxxxx; done");
        plan.caps.stdout = 1000;
        let ctx = env.ctx();
        let left = Labelled(ctx.run_id.clone());
        let r = execute(&plan, &ctx);
        let cap = Termination::CapExceeded(Cap::Stdout);
        assert_eq!(r.termination, cap, "{}", text(&r));
        let risks = &r.execution.residual_risks;
        println!("{}: {risks:?}", ctx.run_id);
        let containers = left.ids();
        let scratch: Vec<_> = std::fs::read_dir(&ctx.temp_root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        // Only a leftover that the run lays to its deadline is forgiven.
        let told: Vec<&String> = risks
            .iter()
            .filter(|r| r.starts_with("left behind: "))
            .collect();
        let late = |r: &&String| LATE.iter().any(|why| r.contains(why));
        let named = |what: &str| told.iter().any(|r| r.contains(what));
        assert!(
            told.iter().all(late)
                && (containers.is_empty() || named(&format!("bh-{}", ctx.run_id)))
                && scratch.iter().all(|s| named(&s.to_string_lossy())),
            "containers {containers:?}, scratch {scratch:?}, risks {risks:?}"
        );
        let clean = containers.is_empty() && scratch.is_empty() && told.is_empty();
        if !clean {
            tolerated(&format!(
                "attempt {attempt} of 3, run {}, was not clean: containers {containers:?}, scratch {scratch:?}, risks {risks:?}",
                ctx.run_id
            ));
        }
        clean
    });
    assert!(clean, "no run of three was cleaned up in 4 s");
}

/// A healthy Docker must show that cleanup works, for a cap found during the run and for one found after it.
#[test]
fn isolated_cleanup_after_a_cap_leaves_nothing() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let mut env = Env::new("clean");
    for (script, cap) in [
        ("while :; do echo xxxxxxxx; done", Cap::Stdout),
        ("dd if=/dev/zero of=big bs=1k count=4096", Cap::ScratchBytes),
    ] {
        let mut plan = iso(script);
        plan.caps.stdout = 1000;
        let mut ctx = env.ctx();
        // Strict removal, not timed: a busy Docker gets longer than the 4 s default.
        ctx.cancel_cleanup = Duration::from_secs(60);
        ctx.docker.limit = Duration::from_secs(300);
        let _cleanup = Labelled(ctx.run_id.clone());
        let r = execute(&plan, &ctx);
        assert_eq!(r.termination, Termination::CapExceeded(cap), "{}", text(&r));
        let filter = format!("label=blindhunk.run={}", ctx.run_id);
        let left = docker(&["ps", "-aq", "--filter", &filter]);
        assert_eq!(left, "", "{cap:?}");
        let risks = &r.execution.residual_risks;
        let told = risks.iter().any(|r| r.starts_with("left behind: "));
        assert!(!told, "{cap:?}: {risks:?}");
    }
}
