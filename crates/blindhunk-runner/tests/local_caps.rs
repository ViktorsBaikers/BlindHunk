//! Trusted-local caps: each cap ends a run as `CapExceeded` (or `Timeout` for wall time) and the
//! run records an honest status per cap. Every test owns a temp root and injects every `Context`
//! field; none reads or mutates the process env. Tests are gated on the observable state of a
//! run (its termination, survivors and leftovers); a watchdog aborts the process so a hang fails
//! instead of stalling. Only the per-cap cases assert on elapsed time (AC-008: the cap plus 5 s);
//! elsewhere it is printed, as evidence.

mod support;

use blindhunk_runner::execute;
use blindhunk_runner::outcome::{Cap, CapRecord, CapStatus, Termination};
#[cfg(target_os = "linux")]
use blindhunk_runner::plan::Plan;
use support::{context, sh};

/// What a host can honestly claim for the polled caps: detected where `/proc` exists.
fn polled() -> CapStatus {
    if cfg!(target_os = "linux") {
        CapStatus::Detected
    } else {
        CapStatus::NotEnforced
    }
}

#[test]
fn trusted_local_cap_statuses_recorded() {
    let _watchdog = support::watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let r = execute(&sh("true"), &context(tmp.path(), Vec::new()));
    assert_eq!(r.termination, Termination::Exited(0));
    let rec = |cap, limit, status| CapRecord { cap, limit, status };
    let enforced = CapStatus::Enforced;
    assert_eq!(
        r.execution.caps,
        [
            rec(Cap::WallTime, 60_000, enforced),
            rec(Cap::Stdout, 1 << 20, enforced),
            rec(Cap::Stderr, 1 << 20, enforced),
            rec(Cap::ScratchBytes, 256 << 20, polled()),
            rec(Cap::ScratchFiles, 10_000, polled()),
            rec(Cap::FileSize, 256 << 20, enforced),
            rec(Cap::Memory, 2 << 30, polled()),
            rec(Cap::Processes, 256, polled()),
            rec(Cap::CpuTime, 60_000, enforced),
            rec(Cap::CpuRate, 2, CapStatus::NotEnforced),
            rec(Cap::ArtifactCount, 64, enforced),
            rec(Cap::ArtifactBytes, 256 << 20, enforced),
        ]
    );

    // Time caps are milliseconds, the others are the plan's own numbers.
    let mut p = sh("true");
    p.caps.wall_time = std::time::Duration::from_millis(2500);
    p.caps.cpu_time = std::time::Duration::from_secs(3);
    (p.caps.memory, p.caps.processes, p.caps.scratch_bytes) = (64 << 20, 16, 1 << 20);
    (p.caps.scratch_files, p.caps.artifact_count) = (100, 5);
    let r = execute(&p, &context(tmp.path(), Vec::new()));
    let limit = |cap| {
        r.execution
            .caps
            .iter()
            .find(|c| c.cap == cap)
            .unwrap()
            .limit
    };
    assert_eq!(limit(Cap::WallTime), 2500);
    assert_eq!(limit(Cap::CpuTime), 3000);
    assert_eq!(limit(Cap::Memory), 64 << 20);
    assert_eq!(limit(Cap::Processes), 16);
    assert_eq!(limit(Cap::ScratchBytes), 1 << 20);
    assert_eq!(limit(Cap::FileSize), 1 << 20);
    assert_eq!(limit(Cap::ScratchFiles), 100);
    assert_eq!(limit(Cap::ArtifactCount), 5);
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use blindhunk_runner::local::procfs::{read_stat, rss_bytes};
    use blindhunk_runner::outcome::{RunObserver, RunResult};
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use support::{Recorder, alive, survivors};

    fn temp_root() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("temp");
        std::fs::create_dir_all(&root).unwrap();
        (tmp, root)
    }

    fn empty_dir(path: &Path) -> bool {
        std::fs::read_dir(path).unwrap().next().is_none()
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A `sleep` duration unique to this test process and `tag`, so a command-line search never
    /// sees another test process or another case.
    fn mark(tag: u32) -> String {
        format!("{}.{tag:03}", 1_000_000 + std::process::id())
    }

    /// Checks on drop, so it runs when an assertion fails too, that nothing named by `mark(tag)`
    /// is alive; it kills what it finds, so a failed case leaks no process either.
    struct Sweep(String);

    impl Sweep {
        fn new(tag: u32) -> Self {
            Self(mark(tag))
        }
    }

    impl Drop for Sweep {
        fn drop(&mut self) {
            let left = survivors(&self.0);
            for pid in &left {
                // SAFETY: plain `kill` of a pid just found running our marked command.
                unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) };
            }
            assert!(
                left.is_empty() || std::thread::panicking(),
                "{} survived: {left:?}",
                self.0
            );
        }
    }

    /// Runs `plan` with a recording observer and checks what every run must leave: no tracked
    /// process alive and an empty temp root.
    fn run_clean(plan: &Plan, root: &Path) -> RunResult {
        let recorder = Arc::new(Recorder::default());
        let mut ctx = context(root, Vec::new());
        ctx.observer = Some(recorder.clone());
        let started = Instant::now();
        let r = execute(plan, &ctx);
        println!(
            "ended in {} ms: {:?}",
            started.elapsed().as_millis(),
            r.termination
        );
        let ids = recorder.identities();
        println!("tracked {} processes", ids.len());
        assert!(
            !ids.is_empty() && ids.iter().all(|id| !alive(id)),
            "a tracked process survived: {ids:?}"
        );
        assert!(empty_dir(root), "scratch was left behind");
        r
    }

    struct Case {
        cap: Cap,
        tag: u32,
        script: String,
        tweak: fn(&mut Plan),
        want: Termination,
    }

    #[test]
    fn trusted_local_each_cap_ends_run_inconclusive() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        let case = |cap, tag, script: &str, tweak: fn(&mut Plan)| Case {
            cap,
            tag,
            script: script.into(),
            tweak,
            want: Termination::CapExceeded(cap),
        };
        let mut cases = vec![
            case(Cap::Stdout, 0, "while :; do echo xxxxxxxx; done", |p| {
                p.caps.stdout = 1000
            }),
            case(Cap::Stderr, 0, "while :; do echo xxxxxxxx >&2; done", |p| {
                p.caps.stderr = 1000
            }),
            case(
                Cap::ScratchBytes,
                1,
                &format!(
                    "for f in a b c; do dd if=/dev/zero of=$f bs=1k count=600 2>/dev/null; done; sleep {}",
                    mark(1)
                ),
                |p| p.caps.scratch_bytes = 1 << 20,
            ),
            case(
                Cap::ScratchFiles,
                2,
                &format!(
                    "i=0; while [ $i -lt 150 ]; do : > f$i; i=$((i+1)); done; sleep {}",
                    mark(2)
                ),
                |p| p.caps.scratch_files = 100,
            ),
            case(
                Cap::FileSize,
                0,
                "exec dd if=/dev/zero of=big bs=1k count=4096",
                |p| p.caps.scratch_bytes = 1 << 20,
            ),
            case(
                Cap::Processes,
                3,
                &format!(
                    "i=0; while [ $i -lt 32 ]; do sleep {} & i=$((i+1)); done; wait",
                    mark(3)
                ),
                |p| p.caps.processes = 16,
            ),
            // One process builds a 128 MiB string with builtins only: no fork, no pipe and no helper
            // program has to start for the memory to become resident.
            case(
                Cap::Memory,
                0,
                "x=aaaaaaaaaaaaaaaa; i=0; while [ $i -lt 23 ]; do x=\"$x$x\"; i=$((i+1)); done; \
                 while :; do :; done",
                |p| p.caps.memory = 64 << 20,
            ),
            case(Cap::CpuTime, 0, "while :; do :; done", |p| {
                p.caps.cpu_time = Duration::from_secs(1)
            }),
            case(
                Cap::ArtifactCount,
                0,
                "for f in a b c d; do echo x > $f; done",
                |p| {
                    p.caps.artifact_count = 2;
                    p.artifacts = ["a", "b", "c", "d"].map(PathBuf::from).to_vec();
                },
            ),
            case(
                Cap::ArtifactBytes,
                0,
                "echo hello > a; echo hello > b",
                |p| {
                    p.caps.artifact_bytes = 10;
                    p.artifacts = ["a", "b"].map(PathBuf::from).to_vec();
                },
            ),
        ];
        cases.push(Case {
            cap: Cap::WallTime,
            tag: 5,
            script: format!("sleep {}", mark(5)),
            tweak: |p| p.caps.wall_time = Duration::from_secs(2),
            want: Termination::Timeout,
        });
        for case in &cases {
            println!("cap {:?}", case.cap);
            let _sweep = Sweep::new(case.tag);
            let mut p = sh(&case.script);
            (case.tweak)(&mut p);
            // Only the two time caps take their own limit to trip; the others trip at once.
            let limit = match case.cap {
                Cap::WallTime => p.caps.wall_time,
                Cap::CpuTime => p.caps.cpu_time,
                _ => Duration::ZERO,
            };
            let started = Instant::now();
            let r = run_clean(&p, &root);
            let took = started.elapsed();
            assert_eq!(r.termination, case.want, "{:?}", case.cap);
            assert!(
                took <= limit + Duration::from_secs(5),
                "{:?} ended {took:?} after the start",
                case.cap
            );
            assert!(
                r.artifacts.is_empty(),
                "a capped run keeps no artifacts: {:?}",
                case.cap
            );
        }
    }

    #[test]
    fn polled_caps_do_not_fire_below_their_limits() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        // One 40 MiB process under a 64 MiB cap, eight processes under 16, three small files under
        // the byte and file caps: the run ends by itself.
        let mut p = sh("dd if=/dev/zero bs=40M count=1 2>/dev/null | sleep 1; \
             i=0; while [ $i -lt 8 ]; do sleep 1 & i=$((i+1)); done; wait; \
             for f in a b c; do echo x > $f; done");
        p.caps.memory = 64 << 20;
        (p.caps.processes, p.caps.scratch_files, p.caps.scratch_bytes) = (16, 100, 1 << 20);
        let r = run_clean(&p, &root);
        assert_eq!(r.termination, Termination::Exited(0));
    }

    /// Holds the first poll until the root is dead, so the loop finds it gone before it can see
    /// the overflow the root writes once `go` exists.
    struct HoldFirstPoll {
        go: PathBuf,
        root: AtomicU32,
    }

    impl RunObserver for HoldFirstPoll {
        fn on_root(&self, pid: u32, _: u64, _: u32) -> io::Result<()> {
            self.root.store(pid, Ordering::SeqCst);
            Ok(())
        }

        fn on_poll(&self, tick: u64) {
            if tick == 1 {
                std::fs::write(&self.go, "").unwrap();
                let root = self.root.load(Ordering::SeqCst);
                Handoff::wait("the root to exit", || {
                    read_stat(Path::new("/proc"), root).is_none_or(|s| s.state == 'Z')
                });
            }
        }
    }

    #[test]
    fn output_over_its_cap_seen_only_after_the_exit_is_a_breach() {
        let _watchdog = support::watchdog();
        let (tmp, root) = temp_root();
        for (redirect, cap) in [("", Cap::Stdout), (">&2", Cap::Stderr)] {
            let go = tmp.path().join(format!("go-{cap:?}"));
            let mut p = sh(&format!(
                "until [ -e {} ]; do sleep 0.01; done; head -c 5000 /dev/zero {redirect}",
                go.display()
            ));
            (p.caps.stdout, p.caps.stderr) = (1000, 1000);
            let mut ctx = context(&root, Vec::new());
            ctx.observer = Some(Arc::new(HoldFirstPoll {
                go,
                root: AtomicU32::new(0),
            }));
            let r = execute(&p, &ctx);
            assert_eq!(r.termination, Termination::CapExceeded(cap));
            assert!(empty_dir(&root), "scratch was left behind");
        }
    }

    #[test]
    fn memory_cap_sums_the_whole_tree() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        let _sweep = Sweep::new(10);
        // Two sibling processes of ~40 MiB each: neither alone is over 64 MiB, together they are.
        let one = format!("dd if=/dev/zero bs=40M count=1 | sleep {}", mark(10));
        let mut p = sh(&format!("({one}) & ({one}) & wait"));
        p.caps.memory = 64 << 20;
        let r = run_clean(&p, &root);
        assert_eq!(r.termination, Termination::CapExceeded(Cap::Memory));
    }

    #[test]
    fn scratch_cap_applies_when_the_child_exits_first() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        let mut p =
            sh("for f in a b c; do dd if=/dev/zero of=$f bs=1k count=600 2>/dev/null; done");
        p.caps.scratch_bytes = 1 << 20;
        let r = run_clean(&p, &root);
        assert_eq!(r.termination, Termination::CapExceeded(Cap::ScratchBytes));
        let mut p = sh("i=0; while [ $i -lt 150 ]; do : > f$i; i=$((i+1)); done");
        p.caps.scratch_files = 100;
        let r = run_clean(&p, &root);
        assert_eq!(r.termination, Termination::CapExceeded(Cap::ScratchFiles));
    }

    #[test]
    fn file_size_cap_maps_sigxfsz_and_a_shell_that_reports_it() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        let big = "dd if=/dev/zero of=big bs=1k count=4096 2>/dev/null";
        let capped = |script: &str| {
            let mut p = sh(script);
            p.caps.scratch_bytes = 1 << 20;
            run_clean(&p, &root).termination
        };
        let hit = Termination::CapExceeded(Cap::FileSize);
        // The root itself dies of SIGXFSZ.
        assert_eq!(capped(&format!("exec {big}")), hit);
        // A shell reports its child's SIGXFSZ death as exit code 153; a file at the limit shows why.
        assert_eq!(capped(&format!("{big}; exit $?")), hit);
        // A child that ignores SIGXFSZ gets EFBIG and exits on its own; the file at the limit is
        // the same evidence, for any non-zero exit.
        assert_eq!(capped(&format!("trap '' XFSZ; {big}; exit $?")), hit);
        assert_eq!(capped(&format!("trap '' XFSZ; exec {big}")), hit);
        // The same exit codes with no file at the limit are the child's own choice, and a
        // clean exit stays clean.
        assert_eq!(capped("exit 153"), Termination::Exited(153));
        assert_eq!(capped("echo x > small; exit 153"), Termination::Exited(153));
        assert_eq!(
            capped("trap '' XFSZ; echo x > small; exit 3"),
            Termination::Exited(3)
        );
        assert_eq!(
            capped(&format!("trap '' XFSZ; {big}; exit 0")),
            Termination::Exited(0)
        );
    }

    #[test]
    fn a_directory_bomb_counts_against_the_scratch_file_cap() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        let _sweep = Sweep::new(30);
        let hit = Termination::CapExceeded(Cap::ScratchFiles);
        let capped = |script: &str| {
            let mut p = sh(script);
            p.caps.scratch_files = 100;
            run_clean(&p, &root).termination
        };
        // The child leaves at once, and while it is still running.
        assert_eq!(capped("seq 1 5000 | xargs mkdir"), hit);
        assert_eq!(
            capped(&format!("seq 1 5000 | xargs mkdir; sleep {}", mark(30))),
            hit
        );
        // Nested directories count too.
        assert_eq!(
            capped("i=0; while [ $i -lt 150 ]; do mkdir d$i; cd d$i; i=$((i+1)); done"),
            hit
        );
    }

    /// Lets one tracked background process settle above `cap` while the root is still alive, then
    /// lets the root exit and waits until it is gone: the poll that follows measures the breach
    /// with the root already dead. The root and the grower coordinate with this observer through
    /// the files `pid`, `go`, `grown` and `exit` in `marks`.
    struct Handoff {
        marks: PathBuf,
        cap: u64,
        root: AtomicU32,
        tracked: Mutex<Vec<u32>>,
        done: AtomicBool,
    }

    impl Handoff {
        /// A poll runs on the test's own thread, so the panic fails the test.
        fn wait(what: &str, until: impl Fn() -> bool) {
            let end = Instant::now() + Duration::from_secs(60);
            while !until() {
                assert!(Instant::now() < end, "waited 60 s for {what}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    impl RunObserver for Handoff {
        fn on_root(&self, pid: u32, _: u64, _: u32) -> io::Result<()> {
            self.root.store(pid, Ordering::SeqCst);
            Ok(())
        }

        fn on_proc(&self, pid: u32, _: u64, _: u32) {
            self.tracked.lock().unwrap().push(pid);
        }

        fn on_poll(&self, _tick: u64) {
            let pid = std::fs::read_to_string(self.marks.join("pid"))
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok());
            let Some(pid) = pid.filter(|p| self.tracked.lock().unwrap().contains(p)) else {
                return;
            };
            if self.done.swap(true, Ordering::SeqCst) {
                return;
            }
            let proc = Path::new("/proc");
            std::fs::write(self.marks.join("go"), "").unwrap();
            // Resident for good: the string is built (growing it peaks far above its final size).
            Self::wait("the grower to grow", || self.marks.join("grown").exists());
            assert!(rss_bytes(proc, pid).is_some_and(|rss| rss >= self.cap));
            std::fs::write(self.marks.join("exit"), "").unwrap();
            let root = self.root.load(Ordering::SeqCst);
            Self::wait("the root to exit", || {
                read_stat(proc, root).is_none_or(|s| s.state == 'Z')
            });
        }
    }

    #[test]
    fn a_breach_seen_at_a_poll_survives_the_root_exiting() {
        let _watchdog = support::watchdog();
        let (tmp, root) = temp_root();
        let marks = tmp.path().join("marks");
        std::fs::create_dir_all(&marks).unwrap();
        let m = marks.display();
        // The grower stays small until `go`, then builds a 64 MiB string and spins; the root
        // leaves once told to. Only the grower is left to carry the breach.
        let script = format!(
            "sh -c 'echo $$ > {m}/pid.tmp; mv {m}/pid.tmp {m}/pid; \
             while [ ! -e {m}/go ]; do :; done; x=aaaaaaaaaaaaaaaa; i=0; \
             while [ $i -lt 22 ]; do x=\"$x$x\"; i=$((i+1)); done; : > {m}/grown; while :; do :; done' & \
             while [ ! -e {m}/exit ]; do :; done; exit 0"
        );
        let handoff = Arc::new(Handoff {
            marks: marks.clone(),
            cap: 16 << 20,
            root: AtomicU32::new(0),
            tracked: Mutex::default(),
            done: AtomicBool::new(false),
        });
        let mut ctx = context(&root, Vec::new());
        ctx.observer = Some(handoff.clone());
        let mut p = sh(&script);
        p.caps.memory = 16 << 20;
        let r = execute(&p, &ctx);
        assert!(handoff.done.load(Ordering::SeqCst), "the handoff never ran");
        assert_eq!(r.termination, Termination::CapExceeded(Cap::Memory));
        let grower = handoff.tracked.lock().unwrap().clone();
        assert!(
            grower
                .iter()
                .all(|pid| read_stat(Path::new("/proc"), *pid).is_none())
        );
        assert!(empty_dir(&root));
    }

    /// Lets a child that shut a scratch directory reopen it only once a poll has run while it
    /// was shut: the child writes `shut` after its `chmod` and spins until `ok` appears.
    struct ReopenAfterAPoll {
        marks: PathBuf,
        seen: AtomicBool,
    }

    impl RunObserver for ReopenAfterAPoll {
        fn on_poll(&self, _tick: u64) {
            // The first tick that sees `shut` has already measured with the directory shut when
            // it returns; the next one lets the child go.
            if self.marks.join("shut").exists() && self.seen.swap(true, Ordering::SeqCst) {
                std::fs::write(self.marks.join("ok"), "").unwrap();
            }
        }
    }

    #[test]
    fn unreadable_scratch_entries_never_end_a_benign_run() {
        let _watchdog = support::watchdog();
        let (tmp, root) = temp_root();
        let marks = tmp.path().join("marks");
        let m = marks.display();
        // A directory shut (0000 or 0444) while polls run and reopened later.
        for mode in ["000", "444"] {
            std::fs::create_dir_all(&marks).unwrap();
            let observer = Arc::new(ReopenAfterAPoll {
                marks: marks.clone(),
                seen: AtomicBool::new(false),
            });
            let mut ctx = context(&root, Vec::new());
            ctx.observer = Some(observer.clone());
            let script = format!(
                "mkdir sub; echo x > sub/f; chmod {mode} sub; : > {m}/shut; \
                 while [ ! -e {m}/ok ]; do :; done; chmod 700 sub"
            );
            let r = execute(&sh(&script), &ctx);
            assert_eq!(r.termination, Termination::Exited(0), "mode {mode}");
            assert!(observer.seen.load(Ordering::SeqCst));
            assert!(empty_dir(&root));
            std::fs::remove_dir_all(&marks).unwrap();
        }
        // Directories left shut at exit, symlinks to big trees, a symlink swapped in for a
        // directory: nothing here is over a cap and nothing may be followed or reported.
        for script in [
            "mkdir sub; chmod 000 sub",
            "mkdir sub; echo x > sub/f; chmod 444 sub",
            "mkdir -p a/b; echo x > a/b/f; chmod 000 a/b a",
            "ln -s /usr usr-link; ln -s /proc proc-link; mkdir d; rmdir d; ln -s /usr d",
        ] {
            let mut p = sh(script);
            p.caps.scratch_files = 100;
            assert_eq!(
                run_clean(&p, &root).termination,
                Termination::Exited(0),
                "{script}"
            );
        }
    }

    #[test]
    fn an_overflow_hidden_in_a_shut_directory_is_caught_by_the_final_walk() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        let mut p = sh(
            "mkdir sub; for f in a b c; do dd if=/dev/zero of=sub/$f bs=1k count=600 2>/dev/null; done; \
             chmod 000 sub",
        );
        p.caps.scratch_bytes = 1 << 20;
        let r = run_clean(&p, &root);
        assert_eq!(r.termination, Termination::CapExceeded(Cap::ScratchBytes));
        let mut p = sh("mkdir sub; seq 1 200 | (cd sub && xargs touch); chmod 000 sub");
        p.caps.scratch_files = 100;
        let r = run_clean(&p, &root);
        assert_eq!(r.termination, Termination::CapExceeded(Cap::ScratchFiles));
    }

    /// A chain `levels` directories deep, made of `mkdir -p` calls of 1500 levels each.
    fn deep_chain(levels: u32) -> String {
        let step = 1500;
        let calls = levels.div_ceil(step);
        format!(
            "for n in $(seq 1 {calls}); do p=$(printf 'd/%.0s' $(seq 1 {step})); mkdir -p $p; cd $p; done"
        )
    }

    fn too_deep(r: &RunResult) -> bool {
        matches!(&r.termination, Termination::BudgetUnobservable(why) if why.contains("128 levels"))
    }

    #[test]
    fn a_deep_tree_is_unobservable_and_is_removed_on_a_default_stack() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        let _sweep = Sweep::new(50);
        // 6,000 levels, built by the child in a moment: far past any recursion or descriptor
        // budget, on this test thread's default stack. No cap is exceeded, but nothing below
        // the limit can be checked: the run ends as unobservable naming the limit, both when
        // the child leaves at once and when it is still running; the scratch is gone either way.
        let chain = deep_chain(6000);
        for script in [chain.clone(), format!("{chain}; sleep {}", mark(50))] {
            let r = run_clean(&sh(&script), &root);
            assert!(too_deep(&r), "{:?}", r.termination);
        }
        // A real breach found on the way down takes precedence: 129 directories are more than 100.
        let mut p = sh(&deep_chain(1500));
        p.caps.scratch_files = 100;
        let r = run_clean(&p, &root);
        assert_eq!(r.termination, Termination::CapExceeded(Cap::ScratchFiles));
    }

    #[test]
    fn removal_survives_a_child_that_predicts_its_staging_names() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        // The child holds the names a deep removal would move trees to: the first name is the
        // directory the tree sits in, which is still there when the move is tried (the order the
        // others are met in is up to the filesystem); the others are a file, a symlink and
        // non-empty directories. Then it builds a tree deeper than the walk's limit and shuts a
        // directory at its bottom, so only a removal that gets there can clear it.
        let script = format!(
            "for n in 2 3 4; do mkdir ../.bh-deep-$PPID-$n; : > ../.bh-deep-$PPID-$n/x; done; \
             : > ../.bh-deep-$PPID-5; ln -s /nonexistent ../.bh-deep-$PPID-6; \
             mkdir ../.bh-deep-$PPID-1; cd ../.bh-deep-$PPID-1; {}; mkdir e; : > e/f; chmod 000 e",
            deep_chain(300)
        );
        let r = run_clean(&sh(&script), &root);
        assert!(too_deep(&r), "{:?}", r.termination);
    }

    #[test]
    fn a_directory_swapped_for_a_symlink_is_never_followed_or_changed() {
        let _watchdog = support::watchdog();
        let (tmp, root) = temp_root();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(outside.join("inner")).unwrap();
        std::fs::write(outside.join("inner/keep"), "keep").unwrap();
        chmod(&outside, 0o755);
        chmod(&outside.join("inner"), 0o755);
        let out = outside.display();
        let unchanged = || {
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&outside), 0o755);
            assert_eq!(mode(&outside.join("inner")), 0o755);
            assert_eq!(std::fs::read(outside.join("inner/keep")).unwrap(), b"keep");
        };
        // A shut subdirectory replaced by a symlink to the outside directory.
        let r = run_clean(
            &sh(&format!(
                "mkdir sub; chmod 000 sub; rmdir sub; ln -s {out} sub"
            )),
            &root,
        );
        assert_eq!(r.termination, Termination::Exited(0));
        unchanged();
        // The scratch directory itself moved aside and replaced by a symlink: it is neither
        // opened up nor removed through, and nothing can be said about what it held.
        let r = execute(
            &sh(&format!(
                "s=$(dirname \"$PWD\"); mv \"$s\" \"$s.moved\"; ln -s {out} \"$s\""
            )),
            &context(&root, Vec::new()),
        );
        assert!(
            matches!(r.termination, Termination::BudgetUnobservable(_)),
            "{:?}",
            r.termination
        );
        unchanged();
        for entry in std::fs::read_dir(&root).unwrap().flatten() {
            std::fs::remove_dir_all(entry.path()).unwrap();
        }
    }

    #[test]
    fn a_scratch_that_cannot_be_walked_at_the_end_is_budget_unobservable() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        // The child removes its whole scratch: no walk can say what it held.
        let r = run_clean(&sh("rm -rf \"$(dirname \"$PWD\")\""), &root);
        assert!(
            matches!(&r.termination, Termination::BudgetUnobservable(why) if why.contains("bh-work-")),
            "{:?}",
            r.termination
        );
    }

    #[test]
    fn proc_unreadable_is_budget_unobservable() {
        let _watchdog = support::watchdog();
        let (tmp, root) = temp_root();
        let marks = tmp.path().join("marks");
        std::fs::create_dir_all(&marks).unwrap();
        let unobservable = |r: &RunResult, path: &Path| match &r.termination {
            Termination::BudgetUnobservable(why) => {
                assert!(why.contains(path.to_str().unwrap()), "{why}")
            }
            other => panic!("expected BudgetUnobservable, got {other:?}"),
        };

        // A `/proc` that cannot be read from the start: nothing runs.
        let shut = tmp.path().join("shut");
        std::fs::create_dir(&shut).unwrap();
        chmod(&shut, 0);
        let mut ctx = context(&root, Vec::new());
        ctx.proc_root = shut.clone();
        let r = execute(&sh(&format!("touch {}/ran", marks.display())), &ctx);
        chmod(&shut, 0o700);
        unobservable(&r, &shut);
        assert!(empty_dir(&marks), "no child may run unobserved");
        assert!(empty_dir(&root));

        // A `/proc` that stops being readable mid-run: the run ends as unobservable, not as the
        // exit code of the child that was killed.
        let link = tmp.path().join("proc");
        std::os::unix::fs::symlink("/proc", &link).unwrap();
        let _sweep = Sweep::new(20);
        let l = link.clone();
        let recorder = Arc::new(Recorder {
            on_poll: Some(Box::new(move |_| {
                if std::fs::symlink_metadata(&l).is_ok_and(|m| m.is_symlink()) {
                    std::fs::remove_file(&l).unwrap();
                    std::fs::create_dir(&l).unwrap();
                    chmod(&l, 0o000);
                }
            })),
            ..Default::default()
        });
        let mut ctx = context(&root, Vec::new());
        ctx.proc_root = link.clone();
        ctx.observer = Some(recorder);
        let r = execute(&sh(&format!("sleep {}", mark(20))), &ctx);
        chmod(&link, 0o700);
        unobservable(&r, &link);
        assert!(empty_dir(&root));
    }

    /// DEC-042: a process name that is not UTF-8 hides nothing from the caps or the kill.
    #[test]
    fn a_child_with_a_non_utf8_name_is_counted_and_killed() {
        let _watchdog = support::watchdog();
        let (tmp, root) = temp_root();
        let under = tmp.path().canonicalize().unwrap();
        // `\xff\xfe`, and a name whose two-byte last letter the kernel cuts at 15 bytes.
        for name in ["\\377\\376", "aaaaaaaaaaaaaa\\303\\251"] {
            // In a new session; `dd` keeps 100 MiB until `sleep` ends, so nothing outlives it.
            let mut p = sh(&format!(
                "n=$(printf '{name}'); cp \"$(command -v dd)\" \"./$n\"; \
                 setsid sh -c '\"./$0\" if=/dev/zero bs=100M count=1 | sleep 75' \"$n\" & sleep 75"
            ));
            p.caps.memory = 64 << 20;
            let r = run_clean(&p, &root);
            assert_eq!(
                r.termination,
                Termination::CapExceeded(Cap::Memory),
                "{name}"
            );
            let left = std::fs::read_dir("/proc").unwrap().flatten().any(|e| {
                std::fs::read_link(e.path().join("exe")).is_ok_and(|exe| exe.starts_with(&under))
            });
            assert!(!left, "{name}: the process is still running");
        }
    }

    /// Points the run's `/proc` at one that holds its root and a record nothing can parse.
    struct Blind(PathBuf);

    impl RunObserver for Blind {
        fn on_root(&self, pid: u32, _: u64, _: u32) -> io::Result<()> {
            let fake = self.0.join("fake");
            std::os::unix::fs::symlink(format!("/proc/{pid}"), fake.join(pid.to_string()))?;
            std::os::unix::fs::symlink(&fake, self.0.join("next"))?;
            std::fs::rename(self.0.join("next"), self.0.join("proc"))
        }
    }

    /// DEC-042: a record that exists but cannot be parsed leaves the caps unmeasured.
    #[test]
    fn a_process_record_that_cannot_be_parsed_ends_the_run_unobservable() {
        let _watchdog = support::watchdog();
        let (tmp, root) = temp_root();
        let _sweep = Sweep::new(30);
        std::fs::create_dir_all(tmp.path().join("fake/4000000")).unwrap();
        std::fs::write(tmp.path().join("fake/4000000/stat"), "no record").unwrap();
        std::os::unix::fs::symlink("/proc", tmp.path().join("proc")).unwrap();
        let mut ctx = context(&root, Vec::new());
        ctx.proc_root = tmp.path().join("proc");
        ctx.observer = Some(Arc::new(Blind(tmp.path().into())));
        let p = sh(&format!("exec sleep {}", mark(30)));
        let r = execute(&p, &ctx);
        assert!(
            matches!(&r.termination, Termination::BudgetUnobservable(why) if why.contains("4000000")),
            "{:?}",
            r.termination
        );
        assert!(empty_dir(&root));
    }

    /// `Blind`, with the unparsable record in `/proc` before the run starts and, when `reused`,
    /// a new one on the same pid once the root is up.
    struct Known {
        blind: Blind,
        reused: bool,
    }

    impl RunObserver for Known {
        fn on_start(&self, _: &blindhunk_runner::outcome::Start) -> io::Result<()> {
            let dir = &self.blind.0;
            std::os::unix::fs::symlink("/proc", dir.join("next"))?;
            std::fs::rename(dir.join("next"), dir.join("proc"))
        }

        fn on_root(&self, pid: u32, starttime: u64, pgid: u32) -> io::Result<()> {
            if self.reused {
                let record = self.blind.0.join("fake/4000000");
                std::fs::remove_dir_all(&record)?;
                std::fs::create_dir(&record)?;
                std::fs::write(record.join("stat"), "no record")?;
            }
            self.blind.on_root(pid, starttime, pgid)
        }

        fn on_poll(&self, _: u64) {
            std::fs::write(self.blind.0.join("polled"), "").unwrap();
        }
    }

    /// DEC-042: what was unreadable before the root started is not the run's evidence; a later
    /// process on the same pid is.
    #[test]
    fn a_process_unreadable_before_the_run_does_not_blind_it() {
        let _watchdog = support::watchdog();
        for reused in [false, true] {
            let (tmp, root) = temp_root();
            std::fs::create_dir_all(tmp.path().join("fake/4000000")).unwrap();
            std::fs::write(tmp.path().join("fake/4000000/stat"), "no record").unwrap();
            std::os::unix::fs::symlink("fake", tmp.path().join("proc")).unwrap();
            let mut ctx = context(&root, Vec::new());
            ctx.proc_root = tmp.path().join("proc");
            ctx.observer = Some(Arc::new(Known {
                blind: Blind(tmp.path().into()),
                reused,
            }));
            // Up until one poll has read `/proc`.
            let polled = tmp.path().join("polled");
            let script = format!("until [ -e {} ]; do sleep 0.01; done", polled.display());
            let r = execute(&sh(&script), &ctx);
            let blinded = matches!(&r.termination, Termination::BudgetUnobservable(_));
            assert_eq!(blinded, reused, "{:?}", r.termination);
            assert!(reused || r.termination == Termination::Exited(0));
        }
    }

    /// A cap measured in the tick that found the unreadable record is the outcome.
    #[test]
    fn a_measured_cap_wins_over_an_unreadable_record() {
        let _watchdog = support::watchdog();
        let (tmp, root) = temp_root();
        let _sweep = Sweep::new(31);
        std::fs::create_dir_all(tmp.path().join("fake/4000000")).unwrap();
        std::fs::write(tmp.path().join("fake/4000000/stat"), "no record").unwrap();
        std::os::unix::fs::symlink("/proc", tmp.path().join("proc")).unwrap();
        let mut ctx = context(&root, Vec::new());
        ctx.proc_root = tmp.path().join("proc");
        ctx.observer = Some(Arc::new(Blind(tmp.path().into())));
        let mut p = sh(&format!("exec sleep {}", mark(31)));
        p.caps.processes = 0;
        let r = execute(&p, &ctx);
        assert_eq!(r.termination, Termination::CapExceeded(Cap::Processes));
    }

    /// Once the root's child is tracked, shows the run a `/proc` where it cannot be read.
    struct Hides {
        dir: PathBuf,
        root: AtomicU32,
        child: AtomicU32,
    }

    impl RunObserver for Hides {
        fn on_root(&self, pid: u32, _: u64, _: u32) -> io::Result<()> {
            self.root.store(pid, Ordering::SeqCst);
            Ok(())
        }

        fn on_proc(&self, pid: u32, _: u64, _: u32) {
            if self
                .child
                .compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                let fake = self.dir.join("fake");
                std::fs::create_dir_all(fake.join(pid.to_string())).unwrap();
                std::fs::write(fake.join(pid.to_string()).join("stat"), "no record").unwrap();
                let root = self.root.load(Ordering::SeqCst);
                std::os::unix::fs::symlink(format!("/proc/{root}"), fake.join(root.to_string()))
                    .unwrap();
                std::os::unix::fs::symlink(&fake, self.dir.join("next")).unwrap();
                std::fs::rename(self.dir.join("next"), self.dir.join("proc")).unwrap();
            }
        }
    }

    /// A tracked process that cannot be read at the final kill is named, and a `/proc` whose
    /// mount options cannot be read is taken for one that hides processes.
    #[test]
    fn a_tracked_process_that_outlives_the_kill_is_reported() {
        let _watchdog = support::watchdog();
        let (tmp, root) = temp_root();
        std::os::unix::fs::symlink("/proc", tmp.path().join("proc")).unwrap();
        let hides = Arc::new(Hides {
            dir: tmp.path().into(),
            root: AtomicU32::new(0),
            child: AtomicU32::new(0),
        });
        let mut ctx = context(&root, Vec::new());
        ctx.proc_root = tmp.path().join("proc");
        ctx.observer = Some(hides.clone());
        // In its own session, so the root's group kill misses it.
        let p = sh(&format!(
            "setsid sleep {} >/dev/null 2>&1 & exec sleep {}",
            mark(32),
            mark(33)
        ));
        let r = execute(&p, &ctx);
        for pid in survivors(&mark(32)) {
            // SAFETY: plain `kill` of a pid just found running our marked command.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
        let child = hides.child.load(Ordering::SeqCst);
        let risks = &r.execution.residual_risks;
        let left = format!("left behind: process {child} ");
        assert!(
            risks.iter().any(|risk| risk.starts_with(&left)),
            "{risks:?}"
        );
        assert!(
            risks.iter().any(
                |risk| risk.contains("(hidepid), so a process that is or becomes non-dumpable")
            ),
            "{risks:?}"
        );
        assert!(
            matches!(r.termination, Termination::BudgetUnobservable(_)),
            "{:?}",
            r.termination
        );
    }

    /// DEC-046: no core dump through a piped `core_pattern`, and the limits of this tier are said.
    #[test]
    fn a_trusted_local_run_cannot_dump_core_and_says_what_it_cannot_hold() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        let p = sh("grep 'core file' /proc/self/limits");
        let r = execute(&p, &context(&root, Vec::new()));
        let line: Vec<&str> = std::str::from_utf8(&r.stdout)
            .unwrap()
            .split_whitespace()
            .collect();
        assert_eq!(line, ["Max", "core", "file", "size", "1", "1", "bytes"]);
        let risks = &r.execution.residual_risks;
        let stays = "for example through systemd, cron or Docker";
        assert!(risks.iter().any(|risk| risk.contains(stays)), "{risks:?}");
    }

    /// Makes the scratch impossible to remove, then fails the start.
    struct Stuck;

    impl RunObserver for Stuck {
        fn on_start(&self, start: &blindhunk_runner::outcome::Start) -> io::Result<()> {
            chmod(&start.temp_root, 0o500);
            Err(io::Error::other("no journal"))
        }
    }

    #[test]
    fn an_early_return_names_the_scratch_it_leaves() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        let mut ctx = context(&root, Vec::new());
        ctx.observer = Some(Arc::new(Stuck));
        let r = execute(&sh("true"), &ctx);
        chmod(&root, 0o700);
        let risks = &r.execution.residual_risks;
        assert!(
            risks.iter().any(|risk| risk.starts_with("left behind: ")),
            "run this test as an ordinary user: {risks:?}"
        );
        assert!(
            matches!(&r.termination, Termination::Error(e) if e.contains("no journal")),
            "{:?}",
            r.termination
        );
    }

    /// Takes the run's stdout for itself, out of the run's reach.
    #[derive(Default)]
    struct Holder(Mutex<Option<std::fs::File>>);

    impl RunObserver for Holder {
        fn on_root(&self, pid: u32, _: u64, _: u32) -> io::Result<()> {
            let pipe = std::fs::File::options()
                .write(true)
                .open(format!("/proc/{pid}/fd/1"))?;
            *self.0.lock().unwrap() = Some(pipe);
            Ok(())
        }
    }

    /// DEC-046: output that something else still holds open is not read to its end, so it cannot
    /// pass.
    #[test]
    fn output_held_open_past_the_run_is_not_a_pass() {
        let _watchdog = support::watchdog();
        let (_tmp, root) = temp_root();
        let mut ctx = context(&root, Vec::new());
        ctx.observer = Some(Arc::new(Holder::default()));
        let r = execute(&sh("sleep 0.5; echo done"), &ctx);
        assert!(
            matches!(&r.termination, Termination::BudgetUnobservable(why) if why.contains("not read to its end")),
            "{:?}",
            r.termination
        );
        assert_eq!(r.stdout, b"done\n");
    }
}
