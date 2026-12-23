#![allow(dead_code, reason = "each test binary uses only some of these helpers")]
//! Shared test helpers: injected contexts, plan and probe builders, a recording observer.

use blindhunk_runner::outcome::{RunObserver, RunResult, Start};
use blindhunk_runner::plan::{
    Arg, Caps, Context, DockerCli, ImageRef, Plan, PlanKind, RunnerMapping, Tier,
};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

pub const GITHUB_SENTINEL: &str = "ghp_sentinel_9f2c71";
pub const AWS_SENTINEL: &str = "aws_sentinel_4d7e02";
pub const SOCK_SENTINEL: &str = "/tmp/ssh-sentinel-agent.sock";

/// A parent environment that holds credential sentinels next to `HOME`.
pub fn sentinel_env(home: &Path) -> Vec<(String, String)> {
    [
        ("HOME", home.to_str().unwrap()),
        ("GITHUB_TOKEN", GITHUB_SENTINEL),
        ("AWS_SECRET_ACCESS_KEY", AWS_SENTINEL),
        ("SSH_AUTH_SOCK", SOCK_SENTINEL),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .to_vec()
}

/// Every field injected; nothing is read from the test process.
pub fn context(temp_root: &Path, parent_env: Vec<(String, String)>) -> Context {
    Context {
        parent_env,
        temp_root: temp_root.to_path_buf(),
        os: std::env::consts::OS.into(),
        docker: DockerCli {
            program: "/nonexistent/docker".into(),
            env: Vec::new(),
            limit: Context::default().docker.limit,
        },
        cgroup_root: "/nonexistent/cgroup".into(),
        proc_root: "/proc".into(),
        cancel: Arc::new(|| false),
        cancel_cleanup: Context::default().cancel_cleanup,
        observer: None,
        run_id: "run-test".into(),
    }
}

pub fn path_env() -> Vec<(String, String)> {
    [("PATH", "/usr/bin:/bin"), ("LANG", "C")]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .to_vec()
}

/// A trusted-local plan for the absolute `program`.
pub fn plan(program: &str, args: &[&str]) -> Plan {
    let mut argv = vec![Arg::Lit(program.into())];
    argv.extend(args.iter().map(|a| Arg::Lit((*a).into())));
    Plan {
        kind: PlanKind::Run,
        tier: Tier::TrustedLocal,
        mapping: RunnerMapping {
            id: "probe".into(),
            program: program.into(),
            image: Some(ImageRef("docker.io/library/busybox:1.37@sha256:00".into())),
            deps: None,
            remedy: "none".into(),
        },
        argv,
        cwd: Default::default(),
        inputs: Vec::new(),
        env: path_env(),
        caps: Caps::default(),
        artifacts: Vec::new(),
        untrusted_candidate: false,
    }
}

/// The probe builder: `/bin/sh -c <script>` with the allowlist `PATH` and `LANG`.
pub fn sh(script: &str) -> Plan {
    plan("/bin/sh", &["-c", script])
}

type Hook = Box<dyn Fn() + Send + Sync>;
type PollHook = Box<dyn Fn(u64) + Send + Sync>;

/// Records every observer call in order and runs optional hooks.
#[derive(Default)]
pub struct Recorder {
    pub events: Mutex<Vec<String>>,
    pub starts: Mutex<Vec<Start>>,
    pub roots: Mutex<Vec<(u32, u64, u32)>>,
    pub procs: Mutex<Vec<(u32, u64, u32)>>,
    pub on_root: Option<Hook>,
    pub on_poll: Option<PollHook>,
    /// Make `on_start` or `on_root` fail, as a journal that cannot be written would.
    pub fail_start: bool,
    pub fail_root: bool,
}

impl Recorder {
    pub fn event_names(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    /// Every identity the run reported: the root, then each descendant.
    pub fn identities(&self) -> Vec<(u32, u64, u32)> {
        let mut all = self.roots.lock().unwrap().clone();
        all.extend(self.procs.lock().unwrap().iter().copied());
        all
    }
}

impl RunObserver for Recorder {
    fn on_start(&self, start: &Start) -> io::Result<()> {
        self.events.lock().unwrap().push("start".into());
        self.starts.lock().unwrap().push(start.clone());
        if self.fail_start {
            return Err(io::Error::other("journal unwritable"));
        }
        Ok(())
    }
    fn on_root(&self, pid: u32, starttime: u64, pgid: u32) -> io::Result<()> {
        self.events.lock().unwrap().push("root".into());
        self.roots.lock().unwrap().push((pid, starttime, pgid));
        if let Some(hook) = &self.on_root {
            hook();
        }
        if self.fail_root {
            return Err(io::Error::other("journal unwritable"));
        }
        Ok(())
    }
    fn on_proc(&self, pid: u32, starttime: u64, pgid: u32) {
        self.procs.lock().unwrap().push((pid, starttime, pgid));
    }
    fn on_poll(&self, tick: u64) {
        self.events.lock().unwrap().push("poll".into());
        if let Some(hook) = &self.on_poll {
            hook(tick);
        }
    }
    fn on_end(&self) {
        self.events.lock().unwrap().push("end".into());
    }
}

/// True when the identity (pid and start time) is still a live, non-zombie process.
#[cfg(target_os = "linux")]
pub fn alive(&(pid, starttime, _): &(u32, u64, u32)) -> bool {
    use blindhunk_runner::local::procfs::read_stat;
    read_stat(Path::new("/proc"), pid).is_some_and(|s| s.starttime == starttime && s.state != 'Z')
}

/// An executable `sh` script at `path` that runs `body`.
pub fn script(path: &Path, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    // `cp` writes the file that runs: a write descriptor held here would be inherited by another
    // test's fork and make the script "Text file busy".
    let draft = path.with_extension("draft");
    std::fs::write(&draft, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o755)).unwrap();
    let copy = std::process::Command::new("cp")
        .arg("-p")
        .args([&draft, path])
        .status();
    assert!(copy.unwrap().success());
    path.to_path_buf()
}

/// What a run names when its cleanup calls, under load, overran their shared deadline.
pub const LATE: [&str; 2] = [
    "the cleanup deadline of a stopped run passed",
    "the output of docker ps was not read to its end in time",
];

/// `blindhunk_runner::execute` for the Docker tests. A cut removal is a tolerated outcome even
/// when the daemon finished it before the test looks, so it is told from what the run said. A
/// test whose subject is that leftover calls the runner itself.
pub fn execute(plan: &Plan, ctx: &Context) -> RunResult {
    let r = blindhunk_runner::execute(plan, ctx);
    let cut = |r: &&String| {
        r.starts_with("left behind: cannot remove ") && LATE.iter().any(|why| r.contains(why))
    };
    let late: Vec<_> = r.execution.residual_risks.iter().filter(cut).collect();
    if !late.is_empty() {
        let id = &ctx.run_id;
        tolerated(&format!("cleanup of bh-{id} overran and said so: {late:?}"));
    }
    r
}

/// Past libtest's capture: a pass by a further attempt or a tolerated outcome must not look like
/// any other. One write of one line, so parallel tests do not mix.
pub fn tolerated(what: &str) {
    let line = format!("TOLERATED: {what}\n");
    io::Write::write_all(&mut io::stderr(), line.as_bytes()).unwrap();
}

/// The docker gate (DEC-014): false only when docker is absent and `BLINDHUNK_REQUIRE_DOCKER` is
/// unset; with it set, absence fails the test.
pub fn docker_gate() -> bool {
    let up = std::process::Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !up {
        assert!(
            std::env::var_os("BLINDHUNK_REQUIRE_DOCKER").is_none(),
            "docker is required but unavailable"
        );
        io::Write::write_all(
            &mut io::stderr(),
            b"NOT-RUN: docker unavailable: `docker version` failed\n",
        )
        .unwrap();
    }
    up
}

/// `docker`'s trimmed stdout; a failed call fails the test with Docker's message.
pub fn docker(args: &[&str]) -> String {
    let out = std::process::Command::new("docker")
        .args(args)
        .output()
        .unwrap();
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "docker {args:?}: {why}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Best effort, for `Drop`: a panic there would abort the whole test binary.
pub fn remove_container(id: &str) {
    let _ = std::process::Command::new("docker")
        .args(["rm", "-f", id])
        .output();
}

/// A run label; whatever still carries it is removed on drop, also when the test fails.
pub struct Labelled(pub String);

impl Labelled {
    fn filter(&self) -> String {
        format!("label=blindhunk.run={}", self.0)
    }

    pub fn ids(&self) -> Vec<String> {
        let out = docker(&["ps", "-a", "-q", "--filter", &self.filter()]);
        out.split_whitespace().map(String::from).collect()
    }
}

impl Drop for Labelled {
    fn drop(&mut self) {
        let listed = std::process::Command::new("docker")
            .args(["ps", "-aq", "--filter", &self.filter()])
            .output();
        for id in listed
            .map_or_else(|_| Vec::new(), |out| out.stdout)
            .split(|b| *b == b'\n')
        {
            if !id.is_empty() {
                remove_container(&String::from_utf8_lossy(id));
            }
        }
    }
}

pub fn flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

/// Aborts the whole test process when dropped late: a hang then fails the run instead of
/// stalling it. The limit is far above any honest test, so it never races a slow machine.
pub struct Watchdog(std::sync::mpsc::Sender<()>);

pub fn watchdog() -> Watchdog {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let test = std::thread::current().name().unwrap_or("?").to_owned();
    std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            // A busy Docker daemon takes minutes over a test of many runs.
            rx.recv_timeout(std::time::Duration::from_secs(600))
        {
            // Not `eprintln!`: libtest would keep the message, and the abort would lose it.
            let _ = io::Write::write_all(
                &mut io::stderr(),
                format!("watchdog: {test} ran past 600 s; aborting the test process\n").as_bytes(),
            );
            std::process::abort();
        }
    });
    Watchdog(tx)
}

/// Pids of live, non-zombie processes whose command line contains `needle`.
#[cfg(target_os = "linux")]
pub fn survivors(needle: &str) -> Vec<u32> {
    use blindhunk_runner::local::procfs::read_stat;
    let proc = Path::new("/proc");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(proc).unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let line = String::from_utf8_lossy(&raw).replace('\0', " ");
        if line.contains(needle) && read_stat(proc, pid).is_some_and(|s| s.state != 'Z') {
            found.push(pid);
        }
    }
    found
}
