#![cfg(target_os = "linux")]
//! Trusted-local backend: env, scratch, process control, cancellation and path guards. Each test
//! owns a temp root and injects every `Context` field; none reads or mutates the process env.
//! Every test runs under a watchdog that aborts the process, so a hang fails instead of stalling.

mod support;

use blindhunk_runner::execute;
use blindhunk_runner::outcome::{
    Backend, Cap, CapStatus, RunResult, TRUSTED_LOCAL_NOTE, TRUSTED_LOCAL_RISKS, Termination,
};
use blindhunk_runner::plan::{Input, Tier};
use blindhunk_runner::scratch::{Mode, Scratch};
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Barrier, Mutex};
use std::time::{Duration, Instant};
use support::{Recorder, alive, context, plan, sentinel_env, sh, survivors};

fn text(r: &RunResult) -> String {
    String::from_utf8_lossy(&r.stdout).into_owned() + &String::from_utf8_lossy(&r.stderr)
}

fn canonical_tmp() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    (tmp, dir)
}

fn empty_dir(path: &Path) -> bool {
    std::fs::read_dir(path).unwrap().next().is_none()
}

#[test]
fn trusted_local_probe_sees_only_allowlist_and_scratch_home() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let (temp_root, real) = (dir.join("temp"), dir.join("real-home"));
    std::fs::create_dir_all(real.join(".ssh")).unwrap();
    std::fs::create_dir_all(&temp_root).unwrap();
    std::fs::write(real.join("marker"), "real-home-bytes").unwrap();
    std::fs::write(real.join(".ssh/id_marker"), "real-ssh-bytes").unwrap();
    let ctx = context(&temp_root, sentinel_env(&real));

    let mut env_plan = plan("/usr/bin/env", &[]);
    env_plan
        .env
        .push(("GITHUB_TOKEN".into(), support::GITHUB_SENTINEL.into()));
    let r = execute(&env_plan, &ctx);
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
    let out = text(&r);
    let mut names: Vec<&str> = out.lines().filter_map(|l| l.split('=').next()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "HOME",
            "LANG",
            "PATH",
            "TMPDIR",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
            "XDG_STATE_HOME"
        ]
    );
    let scratch = r.work_path.parent().unwrap().to_str().unwrap().to_string();
    assert!(r.work_path.starts_with(&temp_root));
    assert!(out.contains(&format!("HOME={scratch}/home\n")), "{out}");
    assert!(out.contains(&format!("TMPDIR={scratch}/tmp\n")), "{out}");
    assert!(
        out.contains(&format!("XDG_STATE_HOME={scratch}/xdg/state\n")),
        "{out}"
    );

    let script = format!(
        "echo cwd=$PWD; echo home=$HOME; \
         [ -e \"$HOME/marker\" ] && echo home-marker=present || echo home-marker=absent; \
         [ -e ~/.ssh/id_marker ] && echo ssh-marker=present || echo ssh-marker=absent; \
         echo abs=$(cat {0}/marker); echo abs-ssh=$(cat {0}/.ssh/id_marker); \
         echo sock=${{SSH_AUTH_SOCK-unset}} gh=${{GITHUB_TOKEN-unset}} aws=${{AWS_SECRET_ACCESS_KEY-unset}}",
        real.display()
    );
    let r = execute(&sh(&script), &ctx);
    let out = text(&r);
    assert_eq!(r.termination, Termination::Exited(0), "{out}");
    let work = r.work_path.to_str().unwrap();
    for line in [
        &format!("cwd={work}"),
        &format!("home={}/home", r.work_path.parent().unwrap().display()),
        "home-marker=absent",
        "ssh-marker=absent",
        "abs=real-home-bytes",
        "abs-ssh=real-ssh-bytes",
        "sock=unset gh=unset aws=unset",
    ] {
        assert!(out.lines().any(|l| l == line), "missing `{line}` in\n{out}");
    }
    assert_eq!(r.execution.tier, Tier::TrustedLocal);
    assert_eq!(r.execution.backend, Backend::Local);
    assert_eq!(r.execution.containment_note, TRUSTED_LOCAL_NOTE);
    assert_eq!(r.execution.residual_risks, TRUSTED_LOCAL_RISKS);
    for sentinel in [
        support::GITHUB_SENTINEL,
        support::AWS_SENTINEL,
        support::SOCK_SENTINEL,
    ] {
        assert!(!text(&r).contains(sentinel) && !format!("{r:?}").contains(sentinel));
    }
    let caps: Vec<_> = r
        .execution
        .caps
        .iter()
        .map(|c| (c.cap, c.limit, c.status))
        .collect();
    assert_eq!(
        caps,
        [
            (Cap::WallTime, 60_000, CapStatus::Enforced),
            (Cap::Stdout, 1 << 20, CapStatus::Enforced),
            (Cap::Stderr, 1 << 20, CapStatus::Enforced),
            (Cap::ScratchBytes, 256 << 20, CapStatus::Detected),
            (Cap::ScratchFiles, 10_000, CapStatus::Detected),
            (Cap::FileSize, 256 << 20, CapStatus::Enforced),
            (Cap::Memory, 2 << 30, CapStatus::Detected),
            (Cap::Processes, 256, CapStatus::Detected),
            (Cap::CpuTime, 60_000, CapStatus::Enforced),
            (Cap::CpuRate, 2, CapStatus::NotEnforced),
            (Cap::ArtifactCount, 64, CapStatus::Enforced),
            (Cap::ArtifactBytes, 256 << 20, CapStatus::Enforced),
        ]
    );
    assert!(empty_dir(&temp_root));
}

#[test]
fn observer_root_before_exec_then_polls() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let (temp_root, rec) = (dir.join("temp"), dir.join("rec"));
    std::fs::create_dir_all(&temp_root).unwrap();
    std::fs::create_dir_all(&rec).unwrap();
    let (root_rec, polled) = (rec.join("root.rec"), rec.join("polled"));
    let (a, b) = (root_rec.clone(), polled.clone());
    let recorder = Arc::new(Recorder {
        on_root: Some(Box::new(move || std::fs::write(&a, "root").unwrap())),
        on_poll: Some(Box::new(move |tick| {
            if tick >= 2 {
                std::fs::write(&b, "polled").unwrap();
            }
        })),
        ..Default::default()
    });
    let mut ctx = context(&temp_root, Vec::new());
    ctx.observer = Some(recorder.clone());
    // The first action of the child looks for the root record; it then waits for the second poll.
    let script = format!(
        "[ -e {} ] && echo root-first || echo root-late; \
         until [ -e {} ]; do sleep 0.02; done; echo polled",
        root_rec.display(),
        polled.display()
    );
    let r = execute(&sh(&script), &ctx);
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
    assert_eq!(text(&r), "root-first\npolled\n");
    let events = recorder.event_names();
    assert_eq!(events[..2], ["start", "root"]);
    assert_eq!(events.last().unwrap(), "end");
    assert!(
        events.iter().filter(|e| *e == "poll").count() >= 2,
        "{events:?}"
    );
    let start = recorder.starts.lock().unwrap()[0].clone();
    assert_eq!(start.tier, Tier::TrustedLocal);
    assert_eq!(start.run_id, "run-test");
    assert_eq!(start.temp_root, temp_root);
    assert!(start.scratch.starts_with(&temp_root) && start.container.is_none());
    let roots = recorder.roots.lock().unwrap().clone();
    assert_eq!(roots.len(), 1);
    let (pid, starttime, pgid) = roots[0];
    assert!(starttime > 0);
    assert_eq!(pid, pgid, "the root leads its own session");
    assert!(empty_dir(&temp_root));
}

#[test]
fn setsid_grandchild_ignoring_sigterm_is_killed() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let temp_root = dir.join("temp");
    std::fs::create_dir_all(&temp_root).unwrap();
    let gpid = dir.join("gpid");
    let recorder = Arc::new(Recorder::default());
    let mut ctx = context(&temp_root, Vec::new());
    ctx.observer = Some(recorder.clone());
    let script = format!(
        "trap '' TERM; \
         setsid sh -c 'trap \"\" TERM; echo $$ > {0}; while :; do sleep 1; done' & \
         until [ -s {0} ]; do sleep 0.02; done; echo ready; while :; do sleep 1; done",
        gpid.display()
    );
    let mut p = sh(&script);
    // The grandchild must be up before this ends, and only the wall cap ends a `Timeout`.
    p.caps.wall_time = Duration::from_secs(10);
    let r = execute(&p, &ctx);
    assert_eq!(r.termination, Termination::Timeout, "{}", text(&r));
    assert!(
        text(&r).contains("ready"),
        "grandchild never started: {}",
        text(&r)
    );
    let grandchild: u32 = std::fs::read_to_string(&gpid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let ids = recorder.identities();
    let seen = ids.iter().find(|(pid, ..)| *pid == grandchild);
    let (_, _, pgid) = seen.expect("setsid grandchild was never tracked");
    assert_eq!(*pgid, grandchild, "the grandchild left the root's session");
    let survivors: Vec<_> = ids.iter().filter(|id| alive(id)).collect();
    assert!(survivors.is_empty(), "survivors: {survivors:?}");
    assert!(empty_dir(&temp_root));
}

#[test]
fn concurrent_runs_disjoint_scratch_and_cleanup() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let (temp_root, bar, src) = (dir.join("temp"), dir.join("bar"), dir.join("src"));
    for d in [&temp_root, &bar, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(src.join("data.txt"), "same input").unwrap();
    let start = Arc::new(Barrier::new(2));
    let runs: Vec<RunResult> = std::thread::scope(|s| {
        let handles: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|me| {
                let (temp_root, bar, src, start) =
                    (temp_root.clone(), bar.clone(), src.clone(), start.clone());
                s.spawn(move || {
                    // Each child writes its own marker, then waits until both have written, so
                    // the two runs are guaranteed to overlap before either looks around.
                    let script = format!(
                        "echo {me} > marker; touch {b}/{me}; \
                         until [ -e {b}/a ] && [ -e {b}/b ]; do sleep 0.02; done; \
                         echo marker=$(cat marker); ls",
                        b = bar.display()
                    );
                    let mut p = sh(&script);
                    p.inputs = vec![Input {
                        rel: "data.txt".into(),
                        root: src.clone(),
                        source: src.join("data.txt"),
                    }];
                    start.wait();
                    execute(&p, &context(&temp_root, Vec::new()))
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_ne!(runs[0].work_path, runs[1].work_path);
    for (run, me) in runs.iter().zip(["a", "b"]) {
        assert_eq!(run.termination, Termination::Exited(0), "{}", text(run));
        assert_eq!(text(run), format!("marker={me}\ndata.txt\nmarker\n"));
        assert!(!run.work_path.exists());
    }
    assert!(empty_dir(&temp_root));
}

#[test]
fn import_and_collect_refuse_symlink_and_dotdot_escapes() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let (temp_root, host) = (dir.join("temp"), dir.join("host"));
    std::fs::create_dir_all(&temp_root).unwrap();
    std::fs::create_dir_all(host.join("secret-dir")).unwrap();
    let outside = host.join("outside.txt");
    std::fs::write(&outside, "host-bytes").unwrap();
    std::fs::write(host.join("secret-dir/passwd"), "host-dir-bytes").unwrap();
    std::fs::write(host.join("good.txt"), "fine").unwrap();
    symlink(&outside, host.join("link-input")).unwrap();
    let before = std::fs::metadata(&outside).unwrap();
    let input = |rel: &str, source: PathBuf| Input {
        rel: rel.into(),
        root: host.clone(),
        source,
    };
    let mut p = sh(&format!(
        "ln -s {0} link-out; ln -s {1} dir-link; echo made > made.txt; mkdir -p sub; echo deep > sub/deep.txt",
        outside.display(),
        host.join("secret-dir").display()
    ));
    p.inputs = vec![
        input("ok.txt", host.join("good.txt")),
        input("link-input", host.join("link-input")),
        input("../escape.txt", host.join("good.txt")),
        input("/abs.txt", host.join("good.txt")),
        input("sub/../../up.txt", host.join("good.txt")),
    ];
    p.artifacts = [
        "made.txt",
        "sub/deep.txt",
        "link-out",
        "dir-link/passwd",
        "../outside.txt",
        "missing.txt",
    ]
    .map(PathBuf::from)
    .to_vec();
    let r = execute(&p, &context(&temp_root, Vec::new()));
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
    let rels = |v: &[blindhunk_runner::outcome::Skipped]| -> Vec<String> {
        v.iter()
            .map(|s| s.rel.to_string_lossy().into_owned())
            .collect()
    };
    assert_eq!(
        rels(&r.skipped_inputs),
        [
            "link-input",
            "../escape.txt",
            "/abs.txt",
            "sub/../../up.txt"
        ]
    );
    assert_eq!(
        rels(&r.refused_artifacts),
        ["link-out", "dir-link/passwd", "../outside.txt"]
    );
    let got: Vec<_> = r
        .artifacts
        .iter()
        .map(|a| (a.rel.to_str().unwrap(), a.bytes.as_slice()))
        .collect();
    assert_eq!(
        got,
        [
            ("made.txt", &b"made\n"[..]),
            ("sub/deep.txt", &b"deep\n"[..])
        ]
    );
    let after = std::fs::metadata(&outside).unwrap();
    assert_eq!(std::fs::read(&outside).unwrap(), b"host-bytes");
    assert_eq!(
        (before.mtime(), before.mtime_nsec()),
        (after.mtime(), after.mtime_nsec())
    );
    assert!(!temp_root.join("up.txt").exists() && !dir.join("escape.txt").exists());
    assert!(empty_dir(&temp_root));
}

#[test]
fn cancel_flag_kills_tree_within_five_seconds() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let temp_root = dir.join("temp");
    std::fs::create_dir_all(&temp_root).unwrap();
    let recorder = Arc::new(Recorder::default());
    let mut ctx = context(&temp_root, Vec::new());
    ctx.observer = Some(recorder.clone());
    // Cancelled once both sleeps are started and tracking has begun.
    let ready = dir.join("ready");
    let (up, seen) = (ready.clone(), recorder.clone());
    let raised: Arc<Mutex<Option<Instant>>> = Arc::default();
    let at = raised.clone();
    ctx.cancel = Arc::new(move || {
        let due = up.exists() && seen.identities().len() >= 3;
        if due {
            at.lock().unwrap().get_or_insert_with(Instant::now);
        }
        due
    });
    let r = execute(
        &sh(&format!(
            "trap '' TERM; sleep 1000 & sleep 1000 & : > {}; while :; do sleep 1; done",
            ready.display()
        )),
        &ctx,
    );
    let took = raised.lock().unwrap().expect("cancelled").elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(r.termination, Termination::Cancelled);
    let ids = recorder.identities();
    assert!(ids.len() >= 3, "root and both sleeps tracked: {ids:?}");
    let survivors: Vec<_> = ids.iter().filter(|id| alive(id)).collect();
    assert!(survivors.is_empty(), "survivors: {survivors:?}");
    assert!(empty_dir(&temp_root));
}

#[test]
fn scratch_is_private_and_removed() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let temp_root = dir.join("temp");
    std::fs::create_dir_all(&temp_root).unwrap();
    let modes: Arc<Mutex<Vec<u32>>> = Arc::default();
    let seen = Arc::new(AtomicBool::new(false));

    // The scratch is owner-only while the child runs, and gone after a normal exit.
    let (m, rt) = (modes.clone(), temp_root.clone());
    let recorder = Arc::new(Recorder {
        on_root: Some(Box::new(move || {
            for entry in std::fs::read_dir(&rt).unwrap() {
                let meta = entry.unwrap().metadata().unwrap();
                m.lock().unwrap().push(meta.permissions().mode() & 0o777);
            }
        })),
        ..Default::default()
    });
    let mut ctx = context(&temp_root, Vec::new());
    ctx.observer = Some(recorder.clone());
    let r = execute(&sh("echo hi"), &ctx);
    assert_eq!(r.termination, Termination::Exited(0));
    assert_eq!(*modes.lock().unwrap(), [0o700]);
    assert!(
        recorder.starts.lock().unwrap()[0]
            .scratch
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("bh-work-")
    );
    assert!(empty_dir(&temp_root));

    // A child that makes unreadable subdirectories cannot make the scratch outlive the run, and
    // keeps its own exit.
    let r = execute(
        &sh("mkdir -p a/b; echo x > a/b/f; chmod 000 a/b a"),
        &context(&temp_root, Vec::new()),
    );
    assert_eq!(r.termination, Termination::Exited(0));
    assert!(empty_dir(&temp_root));

    // A panicking observer unwinds through the run: scratch removed, tree dead.
    let flag = seen.clone();
    let recorder = Arc::new(Recorder {
        on_poll: Some(Box::new(move |_| {
            flag.store(true, Ordering::SeqCst);
            panic!("observer boom");
        })),
        ..Default::default()
    });
    let mut ctx = context(&temp_root, Vec::new());
    ctx.observer = Some(recorder.clone());
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute(&sh("sleep 1000 & while :; do sleep 1; done"), &ctx)
    }));
    assert!(outcome.is_err() && seen.load(Ordering::SeqCst));
    assert!(empty_dir(&temp_root));
    let ids = recorder.identities();
    assert!(
        !ids.is_empty() && ids.iter().all(|id| !alive(id)),
        "{ids:?}"
    );
}

#[test]
fn output_and_cpu_caps_end_the_run() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let temp_root = dir.join("temp");
    std::fs::create_dir_all(&temp_root).unwrap();
    let ctx = context(&temp_root, Vec::new());
    for (script, cap) in [
        ("while :; do echo xxxxxxxx; done", Cap::Stdout),
        ("while :; do echo xxxxxxxx >&2; done", Cap::Stderr),
    ] {
        let mut p = sh(script);
        (p.caps.stdout, p.caps.stderr) = (1000, 1000);
        let r = execute(&p, &ctx);
        assert_eq!(r.termination, Termination::CapExceeded(cap));
        let kept = if cap == Cap::Stdout {
            &r.stdout
        } else {
            &r.stderr
        };
        assert_eq!(kept.len(), 1000, "output is cut at the cap");
    }
    let mut p = sh("while :; do :; done");
    p.caps.cpu_time = Duration::from_secs(1);
    assert_eq!(
        execute(&p, &ctx).termination,
        Termination::CapExceeded(Cap::CpuTime)
    );
    assert!(empty_dir(&temp_root));
}

#[test]
fn a_run_that_cannot_be_tracked_or_journaled_never_starts() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let (temp_root, marks) = (dir.join("temp"), dir.join("marks"));
    std::fs::create_dir_all(&temp_root).unwrap();
    std::fs::create_dir_all(&marks).unwrap();
    let touch = |name: &str| sh(&format!("touch {}/{name}", marks.display()));

    let mut ctx = context(&temp_root, Vec::new());
    ctx.proc_root = "/nonexistent/proc".into();
    let r = execute(&touch("proc"), &ctx);
    assert!(
        matches!(&r.termination, Termination::BudgetUnobservable(why) if why.contains("/nonexistent/proc")),
        "{:?}",
        r.termination
    );

    for (name, fail_start, fail_root) in [("start", true, false), ("root", false, true)] {
        let recorder = Arc::new(Recorder {
            fail_start,
            fail_root,
            ..Default::default()
        });
        let mut ctx = context(&temp_root, Vec::new());
        ctx.observer = Some(recorder);
        let r = execute(&touch(name), &ctx);
        assert!(
            matches!(&r.termination, Termination::Error(why) if why.contains("journal unwritable")),
            "{:?}",
            r.termination
        );
    }
    assert!(
        empty_dir(&marks),
        "no child may run before its root is journaled"
    );
    assert!(empty_dir(&temp_root));
}

/// A `sleep` duration unique to this test process and `tag`, so a command-line search never sees
/// another test process (the same tests may run side by side).
fn mark(tag: u32) -> String {
    format!("{}.{tag}", 1_000_000 + std::process::id())
}

/// A direct child of this process in its session, started before the run. It is not a
/// descendant of any run, so no run may touch it.
fn foreign_child(marker: &str) -> std::process::Child {
    Command::new("/bin/sleep").arg(marker).spawn().unwrap()
}

#[test]
fn foreign_children_are_never_adopted() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let temp_root = dir.join("temp");
    std::fs::create_dir_all(&temp_root).unwrap();
    let mut foreign = [foreign_child(&mark(101)), foreign_child(&mark(102))];
    // The orphan is adopted by this process when its parent exits; the foreign children are not.
    let r = execute(
        &sh(&format!("(sleep {} &); echo ok", mark(103))),
        &context(&temp_root, Vec::new()),
    );
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
    let (orphans, strangers) = (
        survivors(&mark(103)),
        [survivors(&mark(101)), survivors(&mark(102))].concat(),
    );
    for child in &mut foreign {
        let alive = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(alive, "a child this run never started was killed");
    }
    assert!(orphans.is_empty(), "orphan survived: {orphans:?}");
    assert_eq!(strangers.len(), 2, "{strangers:?}");
}

#[test]
fn concurrent_double_fork_orphans_do_not_survive_either_run() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let (temp_root, bar) = (dir.join("temp"), dir.join("bar"));
    std::fs::create_dir_all(&temp_root).unwrap();
    for round in 0..8 {
        let round_bar = bar.join(round.to_string());
        std::fs::create_dir_all(&round_bar).unwrap();
        let start = Arc::new(Barrier::new(2));
        std::thread::scope(|s| {
            for me in ["a", "b"] {
                let (temp_root, round_bar, start) =
                    (temp_root.clone(), round_bar.clone(), start.clone());
                s.spawn(move || {
                    // Both roots leave their orphan and exit together, so neither run is the last.
                    let script = format!(
                        "touch {b}/{me}; until [ -e {b}/a ] && [ -e {b}/b ]; do sleep 0.01; done; (sleep {orphan} &)",
                        b = round_bar.display(),
                        orphan = mark(if me == "a" { 201 } else { 202 })
                    );
                    start.wait();
                    let r = execute(&sh(&script), &context(&temp_root, Vec::new()));
                    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
                });
            }
        });
        let left = [survivors(&mark(201)), survivors(&mark(202))].concat();
        assert!(left.is_empty(), "round {round}: orphans survived: {left:?}");
    }
}

#[test]
fn fork_loops_are_stopped_before_they_are_killed() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let temp_root = dir.join("temp");
    std::fs::create_dir_all(&temp_root).unwrap();

    // Cancelled mid-run, the loop is still forking while the tree is signalled.
    let recorder = Arc::new(Recorder::default());
    let mut ctx = context(&temp_root, Vec::new());
    ctx.observer = Some(recorder.clone());
    let seen = recorder.clone();
    ctx.cancel = Arc::new(move || seen.identities().len() > 2);
    let r = execute(
        &sh(&format!("while :; do sleep {} & done", mark(301))),
        &ctx,
    );
    assert_eq!(r.termination, Termination::Cancelled);
    let ids = recorder.identities();
    assert!(ids.len() > 2, "the loop forked: {ids:?}");
    let survivors_by_id: Vec<_> = ids.iter().filter(|id| alive(id)).collect();
    assert!(survivors_by_id.is_empty(), "survivors: {survivors_by_id:?}");
    assert_eq!(survivors(&mark(301)), Vec::<u32>::new());

    // A cap kill skips SIGTERM, so the stop sweep alone has to outrun the forking.
    let mut p = sh(&format!(
        "while :; do sleep {} & echo xxxxxxxxxxxxxxxx; done",
        mark(302)
    ));
    p.caps.stdout = 1000;
    let r = execute(&p, &context(&temp_root, Vec::new()));
    assert_eq!(r.termination, Termination::CapExceeded(Cap::Stdout));
    assert_eq!(survivors(&mark(302)), Vec::<u32>::new());
    assert!(empty_dir(&temp_root));
}

#[test]
fn cpu_cap_holds_when_sigxcpu_is_ignored_or_wrapped() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let temp_root = dir.join("temp");
    std::fs::create_dir_all(&temp_root).unwrap();
    let ctx = context(&temp_root, Vec::new());
    for script in [
        // Ignored SIGXCPU: the kernel escalates to SIGKILL at the hard limit.
        "trap '' XCPU; while :; do :; done",
        // The child dies of SIGXCPU and the shell reports it as exit code 152.
        "sh -c 'while :; do :; done'; exit $?",
        // The child ignores SIGXCPU and dies of SIGKILL: exit code 137.
        "sh -c \"trap '' XCPU; while :; do :; done\"; exit $?",
    ] {
        let mut p = sh(script);
        p.caps.cpu_time = Duration::from_secs(1);
        let r = execute(&p, &ctx);
        assert_eq!(
            r.termination,
            Termination::CapExceeded(Cap::CpuTime),
            "{script}"
        );
    }
    // Exit codes alone prove nothing: a run that only looks like a cap death is not one.
    let r = execute(&sh("exit 152"), &ctx);
    assert_eq!(r.termination, Termination::Exited(152));
    assert!(empty_dir(&temp_root));
}

#[test]
fn wall_cap_times_out_and_term_gets_a_clean_exit_grace() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let temp_root = dir.join("temp");
    std::fs::create_dir_all(&temp_root).unwrap();
    let ctx = context(&temp_root, Vec::new());
    let mut p = sh(&format!("sleep {}", mark(401)));
    p.caps.wall_time = Duration::from_millis(300);
    assert_eq!(execute(&p, &ctx).termination, Termination::Timeout);
    // The TERM handler outlives the signal by a moment and then exits by itself; a SIGKILL
    // straight away would never print. Cancelling once the trap exists keeps a slow start from
    // racing the signal.
    let ready = dir.join("ready");
    let mut ctx = context(&temp_root, Vec::new());
    let flag = ready.clone();
    ctx.cancel = Arc::new(move || flag.exists());
    let p = sh(&format!(
        "trap 'sleep 0.3; echo clean-exit; exit 7' TERM; touch {}; sleep {} & wait",
        ready.display(),
        mark(402)
    ));
    let r = execute(&p, &ctx);
    assert_eq!(r.termination, Termination::Cancelled);
    // Stdout only: the shell may add its own `Terminated` job notice on stderr when it reaps the
    // background `sleep` that the same TERM killed.
    assert_eq!(String::from_utf8_lossy(&r.stdout), "clean-exit\n");
    assert_eq!(
        [survivors(&mark(401)), survivors(&mark(402))].concat(),
        Vec::<u32>::new()
    );
}

#[test]
fn concurrent_runs_with_failing_journals_both_end_in_errors() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let temp_root = dir.join("temp");
    std::fs::create_dir_all(&temp_root).unwrap();
    for _ in 0..20 {
        let start = Arc::new(Barrier::new(2));
        std::thread::scope(|s| {
            for _ in 0..2 {
                let (temp_root, start) = (temp_root.clone(), start.clone());
                s.spawn(move || {
                    let recorder = Arc::new(Recorder {
                        fail_root: true,
                        ..Default::default()
                    });
                    let mut ctx = context(&temp_root, Vec::new());
                    ctx.observer = Some(recorder);
                    start.wait();
                    let r = execute(&sh("exit 0"), &ctx);
                    assert!(
                        matches!(r.termination, Termination::Error(_)),
                        "{:?}",
                        r.termination
                    );
                });
            }
        });
    }
    assert!(empty_dir(&temp_root));
}

/// `RLIMIT_CPU` works in whole seconds (SIGXCPU at `secs`, SIGKILL at `secs + 1`), so a cap of a
/// few hundred milliseconds does not make an idle process's SIGKILL a cap death.
#[test]
fn a_short_cpu_cap_does_not_turn_every_sigkill_into_a_cap_death() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let temp_root = dir.join("temp");
    std::fs::create_dir_all(&temp_root).unwrap();
    let ctx = context(&temp_root, Vec::new());
    for (script, want) in [
        ("kill -9 $$", Termination::Signaled(9)),
        ("sh -c 'kill -9 $$'; exit $?", Termination::Exited(137)),
        ("sh -c 'kill -24 $$'; exit $?", Termination::Exited(152)),
    ] {
        let mut p = sh(script);
        p.caps.cpu_time = Duration::from_millis(200);
        assert_eq!(execute(&p, &ctx).termination, want, "{script}");
    }
    assert!(empty_dir(&temp_root));
}

#[test]
fn cpu_cap_needs_one_process_at_the_cap_not_a_busy_subtree() {
    let _watchdog = support::watchdog();
    let (_tmp, dir) = canonical_tmp();
    let temp_root = dir.join("temp");
    std::fs::create_dir_all(&temp_root).unwrap();
    // Burns 1.05 s of its own CPU time (105 ticks), read from its own stat without forking.
    let burn = "burn() { while :; do read -r l < /proc/$$/stat; set -- ${l##*) }; \
                [ $((${12} + ${13})) -ge 105 ] && break; done; }";
    // The root and its child each use 1.05 s, 2.1 s together against a 2 s cap, then the root
    // dies of SIGKILL: no single process reached the cap, so this is not a CPU cap death.
    let mut p = sh(&format!("{burn}; burn; sh -c '{burn}; burn'; kill -9 $$"));
    p.caps.cpu_time = Duration::from_secs(2);
    let r = execute(&p, &context(&temp_root, Vec::new()));
    assert_eq!(r.termination, Termination::Signaled(9), "{}", text(&r));
    assert!(empty_dir(&temp_root));
}

/// Run in a new user and mount namespace, so the mount is private and goes with the process;
/// all it can reach is this test's own temp directory.
#[test]
fn scratch_removal_never_crosses_a_mount() {
    const CASE: &str = "BH_NAMESPACE_CASE";
    if std::env::var_os(CASE).is_none() {
        let unshare = |args: &[&str]| {
            let mut command = Command::new("unshare");
            command
                .args(["-Umr", "--propagation", "private"])
                .args(args);
            command.env(CASE, "1").output()
        };
        if !unshare(&["true"]).is_ok_and(|o| o.status.success()) {
            assert!(
                std::env::var_os("BLINDHUNK_REQUIRE_USERNS").is_none(),
                "user namespaces are required but unavailable"
            );
            std::io::stderr()
                .write_all(b"NOT-RUN: no unprivileged user and mount namespace\n")
                .unwrap();
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let name = "scratch_removal_never_crosses_a_mount";
        for kernel in ["openat2", "no-openat2"] {
            let mut command = Command::new("unshare");
            command.args(["-Umr", "--propagation", "private"]);
            command.arg(&exe).args([name, "--exact", "--nocapture"]);
            let out = command.env(CASE, kernel).output().unwrap();
            let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success() && said.contains("1 passed"),
                "{kernel}: {said}"
            );
        }
        return;
    }
    #[cfg(target_os = "linux")]
    if std::env::var(CASE).unwrap() == "no-openat2" {
        refuse(libc::SYS_openat2, libc::ENOSYS);
    }
    let (_tmp, tmp) = canonical_tmp();
    let victim = tmp.join("victim");
    std::fs::create_dir_all(victim.join("sub")).unwrap();
    std::fs::write(victim.join("sub/keep"), "x").unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o750)).unwrap();
    let scratch = Scratch::create(&tmp, Mode::Private).unwrap();
    let path = scratch.path().to_path_buf();
    std::fs::write(path.join("work/own"), "y").unwrap();
    let target = path.join("work/a mnt\\x");
    std::fs::create_dir(&target).unwrap();
    let status = Command::new("mount")
        .arg("--bind")
        .args([&victim, &target])
        .status()
        .unwrap();
    assert!(status.success());
    scratch.open_up();
    drop(scratch);
    assert!(
        victim.join("sub/keep").exists(),
        "removal crossed the mount"
    );
    assert_eq!(std::fs::metadata(&victim).unwrap().mode() & 0o777, 0o750);
    assert!(path.join("work/own").exists(), "something was removed");
    let status = Command::new("umount").arg(&target).status().unwrap();
    assert!(status.success());
}

/// Makes this thread, and what it spawns, see a system call fail: a sandbox or an older kernel.
#[cfg(target_os = "linux")]
fn refuse(call: libc::c_long, errno: libc::c_int) {
    let stmt = |code: u32, k: u32, jf: u8| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };
    let mut filter = [
        stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
        stmt(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, call as u32, 1),
        stmt(
            libc::BPF_RET | libc::BPF_K,
            libc::SECCOMP_RET_ERRNO | errno as u32,
            0,
        ),
        stmt(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW, 0),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: both calls take integers and a filter program that outlives them.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        let mode = libc::SECCOMP_MODE_FILTER;
        assert_eq!(libc::prctl(libc::PR_SET_SECCOMP, mode, &program), 0);
    }
}

/// A temp root the user may write and enter but not list, like a `/tmp` of mode 1733.
#[test]
fn a_write_only_temp_root_is_enough() {
    let (_tmp, tmp) = canonical_tmp();
    let root = tmp.join("root");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o300)).unwrap();
    let result = execute(&sh("echo ok"), &context(&root, Vec::new()));
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(result.termination, Termination::Exited(0));
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0, "scratch left");
}
