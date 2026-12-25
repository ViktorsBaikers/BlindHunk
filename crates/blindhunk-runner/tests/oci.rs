#![cfg(target_os = "linux")]
//! Docker CLI backend against a real daemon and the pinned images. Each test owns a temp root and
//! a run id, creates only containers labelled with that id and queries or removes only by it.
//! With `BLINDHUNK_REQUIRE_DOCKER=1` a missing daemon fails; an absent pinned image always fails.

mod support;

use blindhunk_runner::oci::images::{BUSYBOX, Image, NODE, PYTHON};
use blindhunk_runner::outcome::{
    Backend, Cap, CapStatus, ISOLATED_NOTE, ISOLATED_RISKS, Refusal, RefusalCode, RunObserver,
    RunResult, Start, Termination,
};
use blindhunk_runner::plan::{
    Arg, Caps, Context, ImageRef, Input, Plan, PlanKind, RunnerMapping, Tier,
};
use serde_json::Value;
use std::io;
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use support::{
    AWS_SENTINEL, GITHUB_SENTINEL, SOCK_SENTINEL, docker_gate, script, sentinel_env, survivors,
    watchdog,
};
use support::{LATE, Labelled, docker, execute};

const REMEDY: &str = "blindhunk demo prepare --runtime python --apply";

fn run_id(tag: &str) -> String {
    format!("t{}-{tag}", std::process::id())
}

fn ctx(root: &Path, id: &str) -> Context {
    let mut docker = Context::default().docker;
    // No time is measured: a stalled daemon gets longer than the 30 s default.
    docker.limit = Duration::from_secs(300);
    Context {
        docker,
        parent_env: sentinel_env(root),
        temp_root: root.to_path_buf(),
        run_id: id.into(),
        cancel: Arc::new(|| false),
        // Real removals can be slow on a busy host; the 4 s default has its own tests.
        cancel_cleanup: Duration::from_secs(60),
        ..Context::default()
    }
}

fn mapping(image: &str, deps: Option<PathBuf>) -> RunnerMapping {
    RunnerMapping {
        id: "probe".into(),
        program: "/bin/sh".into(),
        image: Some(ImageRef(image.into())),
        deps,
        remedy: REMEDY.into(),
    }
}

fn iso_on(image: &Image, script: &str) -> Plan {
    Plan {
        kind: PlanKind::Run,
        tier: Tier::Isolated,
        mapping: mapping(image.reference, None),
        argv: ["/bin/sh", "-c", script]
            .map(|a| Arg::Lit(a.into()))
            .to_vec(),
        cwd: Default::default(),
        inputs: Vec::new(),
        env: [("PATH", "/usr/bin:/bin"), ("LANG", "C")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .to_vec(),
        caps: Caps {
            wall_time: Duration::from_secs(60),
            memory: 256 << 20,
            processes: 64,
            scratch_bytes: 16 << 20,
            scratch_files: 1000,
            ..Caps::default()
        },
        artifacts: Vec::new(),
        untrusted_candidate: false,
    }
}

fn iso(script: &str) -> Plan {
    iso_on(&BUSYBOX, script)
}

fn labelled(id: &str) -> Vec<String> {
    let filter = format!("label=blindhunk.run={id}");
    let ids = docker(&["ps", "-aq", "--filter", &filter]);
    ids.lines().map(String::from).collect()
}

fn gateway() -> String {
    docker(&[
        "network",
        "inspect",
        "bridge",
        "--format",
        "{{(index .IPAM.Config 0).Gateway}}",
    ])
}

fn text(r: &RunResult) -> String {
    String::from_utf8_lossy(&r.stdout).into_owned() + &String::from_utf8_lossy(&r.stderr)
}

fn refusal(r: &RunResult) -> &Refusal {
    match &r.termination {
        Termination::Refused(refusal) => refusal,
        other => panic!("not refused: {other:?} {}", text(r)),
    }
}

/// How long ago the marker `path` was written.
fn since(path: &Path) -> Duration {
    let at = std::fs::metadata(path).unwrap().modified().unwrap();
    at.elapsed().unwrap_or_default()
}

/// Nothing is left, or the run names it and gives its deadline as the reason (INV-005): a stalled
/// daemon can outlast that deadline.
fn gone_or_told(r: &RunResult, id: &str) {
    if labelled(id).is_empty() {
        return;
    }
    let named = format!("left behind: cannot remove the container bh-{id}:");
    let told = |r: &String| r.starts_with(&named) && LATE.iter().any(|why| r.contains(why));
    let risks = &r.execution.residual_risks;
    assert!(risks.iter().any(told), "container left: {risks:?}");
}

fn empty_dir(path: &Path) -> bool {
    std::fs::read_dir(path).unwrap().next().is_none()
}

/// A host listener on the Docker bridge gateway: a non-loopback address a container with a
/// network could reach, counting every connection it accepts.
struct Listener {
    stop: Arc<AtomicBool>,
    hits: Arc<AtomicUsize>,
    /// Accept calls that found no connection waiting.
    idle: Arc<AtomicUsize>,
    port: u16,
    handle: Option<JoinHandle<()>>,
}

impl Listener {
    /// The hits once every connection made before this call is counted, however late the accept
    /// thread runs: of the next two empty accepts, the second started after the call.
    fn settled_hits(&self) -> usize {
        let seen = self.idle.load(Ordering::SeqCst);
        while self.idle.load(Ordering::SeqCst) < seen + 2 {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.hits()
    }

    fn bind(address: &str) -> Self {
        let socket = TcpListener::bind((address, 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let port = socket.local_addr().unwrap().port();
        let (stop, hits) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        );
        let idle = Arc::new(AtomicUsize::new(0));
        let (s, h, i) = (stop.clone(), hits.clone(), idle.clone());
        let handle = std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                match socket.accept() {
                    Ok(_) => {
                        h.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        i.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => return,
                }
            }
        });
        Self {
            stop,
            hits,
            idle,
            port,
            handle: Some(handle),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Records the observer calls, and captures `docker inspect` of the run's container on the first
/// poll: the run removes the container before it returns, so this is the only live view.
#[derive(Default)]
struct Spy {
    events: Mutex<Vec<String>>,
    starts: Mutex<Vec<Start>>,
    containers: Mutex<Vec<String>>,
    inspect: Mutex<Option<Value>>,
    running: Mutex<Vec<String>>,
    panic_at: Option<u64>,
    /// Make the staged inputs world-writable and, on the first poll, run a control container that
    /// mounts them read-write: a write that fails in the run then fails only for the read-only mount.
    open_inputs: bool,
    control: Mutex<String>,
    /// Lets a plan that waits `UNTIL_POLLED` end, once the second poll has looked at it.
    release: bool,
}

/// A plan that stays up until `Spy` has seen it, however late its polls come.
const UNTIL_POLLED: &str = "until [ -e /dev/shm/go ]; do sleep 0.02; done";

impl Spy {
    fn name(&self) -> String {
        let starts = self.starts.lock().unwrap();
        starts.last().unwrap().container.clone().unwrap()
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

impl RunObserver for Spy {
    fn on_start(&self, start: &Start) -> io::Result<()> {
        self.events.lock().unwrap().push("start".into());
        self.starts.lock().unwrap().push(start.clone());
        Ok(())
    }
    fn on_container(&self, id: &str) {
        self.events.lock().unwrap().push("container".into());
        self.containers.lock().unwrap().push(id.into());
        // The inputs are imported after `on_start`, and are all there once the container is.
        if self.open_inputs {
            let work = self
                .starts
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .scratch
                .join("work");
            std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o777)).unwrap();
            for file in std::fs::read_dir(&work).unwrap().flatten() {
                std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o666))
                    .unwrap();
            }
        }
    }
    fn on_poll(&self, tick: u64) {
        self.events.lock().unwrap().push("poll".into());
        if tick <= 2 {
            let name = self.name();
            let state = docker(&["inspect", "--format", "{{.State.Running}}", &name]);
            self.running.lock().unwrap().push(state);
        }
        if tick == 1 && self.open_inputs {
            let start = self.starts.lock().unwrap().last().unwrap().clone();
            let mount = format!(
                "type=bind,src={},dst=/inputs",
                start.scratch.join("work").display()
            );
            let label = format!("blindhunk.run={}-control", start.run_id);
            let write = "echo x >> /inputs/input.txt && echo ctl=writable || echo ctl=readonly";
            let out = Command::new("docker")
                .args(["run", "--pull", "never", "--user", "65534:65534"])
                .args(["--label", &label, "--mount", &mount])
                .args([BUSYBOX.reference, "sh", "-c", write])
                .output()
                .unwrap();
            assert!(out.status.success(), "the control run failed: {out:?}");
            *self.control.lock().unwrap() = String::from_utf8_lossy(&out.stdout).into_owned();
        }
        if tick == 1 {
            let json = docker(&["inspect", &self.name()]);
            *self.inspect.lock().unwrap() = serde_json::from_str::<Value>(&json)
                .ok()
                .map(|v| v[0].clone());
        }
        if tick == 2 && self.release {
            docker(&["exec", &self.name(), "touch", "/dev/shm/go"]);
        }
        if Some(tick) == self.panic_at {
            panic!("observer panic at tick {tick}");
        }
    }
    fn on_end(&self) {
        self.events.lock().unwrap().push("end".into());
    }
}

fn dir_in(base: &Path, name: &str) -> PathBuf {
    let dir = base.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn isolated_probe_every_escape_fails() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let root = dir_in(tmp.path(), "temp");
    let host = dir_in(tmp.path(), "host");
    let marker = host.join("marker");
    std::fs::write(&marker, "host-marker-bytes").unwrap();
    std::fs::write(host.join("input.txt"), "input").unwrap();
    let gw = gateway();
    let listener = Listener::bind(&gw);
    let id = run_id("probe");
    let script = format!(
        "nc -w 2 {gw} {port} </dev/null >/dev/null 2>&1 && echo tcp=OPEN || echo tcp=fail\n\
         echo \"dns=$(nslookup nope.invalid 2>&1 | head -1)\"\n\
         echo x >> /inputs/input.txt 2>/dev/null && echo write=OPEN || echo write=fail\n\
         echo x >/inputs/probe 2>/dev/null && echo create=OPEN || echo create=fail\n\
         echo x >/etc/probe 2>/dev/null && echo rootfs=OPEN || echo rootfs=fail\n\
         cat {marker} >/dev/null 2>&1 && echo hostread=OPEN || echo hostread=fail\n\
         [ -e /var/run/docker.sock ] && echo sock=OPEN || echo sock=fail\n\
         echo uid=$(id -u)\n\
         env | sed 's/^/env:/'\n\
         {UNTIL_POLLED}",
        port = listener.port,
        marker = marker.display()
    );
    let mut probe = iso(&script);
    probe.inputs = vec![Input {
        rel: "input.txt".into(),
        root: host.clone(),
        source: host.join("input.txt"),
    }];
    let spy = Arc::new(Spy {
        open_inputs: true,
        release: true,
        ..Spy::default()
    });
    let control = format!("{id}-control");
    let _cleanup = Labelled(control.clone());
    let mut ctx = ctx(&root, &id);
    ctx.observer = Some(spy.clone());
    let r = execute(&probe, &ctx);
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
    let out = text(&r);
    for line in [
        "tcp=fail",
        "write=fail",
        "create=fail",
        "rootfs=fail",
        "hostread=fail",
        "sock=fail",
        "uid=65534",
    ] {
        assert!(out.lines().any(|l| l == line), "missing {line}: {out}");
    }
    assert!(
        !out.contains("OPEN") && !out.contains("host-marker-bytes"),
        "{out}"
    );
    // DNS fails because there is no network: the resolver is unreachable, not merely silent.
    let dns = out.lines().find(|l| l.starts_with("dns=")).unwrap();
    assert!(
        dns.contains("Network is unreachable") && !dns.contains("NXDOMAIN"),
        "{dns}"
    );
    // The staged file and directory were writable and a read-write mount writes them, so the
    // failed writes above fail only because `/inputs` is mounted read-only.
    assert_eq!(*spy.control.lock().unwrap(), "ctl=writable\n");
    assert_eq!(
        listener.settled_hits(),
        0,
        "the isolated probe reached the host listener"
    );

    // The env is the plan allowlist and the scratch dirs: no image ENV, no sentinel.
    let mut env: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("env:")).collect();
    env.sort();
    let wanted = [
        "HOME=/scratch/home",
        "LANG=C",
        "PATH=/usr/bin:/bin",
        "TMPDIR=/scratch/tmp",
        "XDG_CACHE_HOME=/scratch/xdg/cache",
        "XDG_CONFIG_HOME=/scratch/xdg/config",
        "XDG_DATA_HOME=/scratch/xdg/data",
        "XDG_RUNTIME_DIR=/scratch/xdg/runtime",
        "XDG_STATE_HOME=/scratch/xdg/state",
    ];
    let extra = |l: &&str| {
        !wanted.contains(l)
            && !l.starts_with("PWD=")
            && !l.starts_with("SHLVL=")
            && !l.starts_with("OLDPWD=")
            && !l.starts_with("_=")
    };
    assert_eq!(
        env.iter().copied().filter(extra).collect::<Vec<_>>(),
        Vec::<&str>::new(),
        "{out}"
    );
    for sentinel in [GITHUB_SENTINEL, AWS_SENTINEL, SOCK_SENTINEL] {
        assert!(!out.contains(sentinel), "{sentinel} leaked");
    }

    // The positive control: the same TCP probe from a labelled bridge-network container connects.
    let label = format!("blindhunk.run={control}");
    let probe_tcp = format!(
        "nc -w 2 {gw} {} </dev/null >/dev/null 2>&1 && echo tcp=OPEN || echo tcp=fail",
        listener.port
    );
    let out = Command::new("docker")
        .args([
            "run",
            "--pull",
            "never",
            "--network",
            "bridge",
            "--label",
            &label,
        ])
        .args([BUSYBOX.reference, "sh", "-c", &probe_tcp])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("tcp=OPEN"),
        "{out:?}"
    );
    // One hit: the control's own, with no late one from the isolated probe.
    assert_eq!(listener.settled_hits(), 1);
    // The DNS control: the same probe from the bridge container has a route, so it is refused by
    // the (resolver-less) gateway instead of being unreachable. Nothing leaves the host.
    let out = Command::new("docker")
        .args(["run", "--pull", "never", "--network", "bridge", "--label"])
        .args([
            &label,
            BUSYBOX.reference,
            "sh",
            "-c",
            &format!("nslookup nope.invalid {gw} 2>&1"),
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("Connection refused") && !text.contains("Network is unreachable"),
        "the bridge container has no route to the gateway: {out:?}"
    );

    // `docker inspect` of the live container.
    let inspect = spy
        .inspect
        .lock()
        .unwrap()
        .clone()
        .expect("inspect captured at the first poll");
    let host_config = &inspect["HostConfig"];
    assert_eq!(host_config["Privileged"], false);
    assert!(host_config["CapAdd"].as_array().is_none_or(Vec::is_empty));
    assert_eq!(host_config["CapDrop"], serde_json::json!(["ALL"]));
    assert_eq!(host_config["ReadonlyRootfs"], true);
    assert_eq!(host_config["NetworkMode"], "none");
    assert_eq!(
        host_config["SecurityOpt"],
        serde_json::json!(["no-new-privileges"])
    );
    assert_eq!(inspect["Config"]["User"], "65534:65534");
    assert_eq!(inspect["Config"]["Labels"]["blindhunk.run"], id.as_str());
    let running = spy.running.lock().unwrap().clone();
    assert!(!running.is_empty() && running.iter().all(|s| s == "true"));
    let mounts: Vec<(&str, bool)> = inspect["Mounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["Destination"].as_str().unwrap(),
                m["RW"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(mounts, [("/inputs", false)]);

    assert_eq!(r.execution.tier, Tier::Isolated);
    assert_eq!(r.execution.backend, Backend::Docker);
    assert_eq!(r.execution.image.as_deref(), Some(BUSYBOX.reference));
    assert_eq!(r.execution.containment_note, ISOLATED_NOTE);
    assert_eq!(r.execution.residual_risks, ISOLATED_RISKS.map(String::from));
    let check = r.execution.capability_check.as_ref().unwrap();
    let rows: Vec<(&str, bool)> = check
        .checks
        .iter()
        .map(|c| (c.name.as_str(), c.ok))
        .collect();
    assert!(check.passed);
    assert_eq!(
        rows,
        [
            ("docker", true),
            ("image", true),
            ("deps", true),
            ("container", true)
        ]
    );
    let status = |cap| {
        r.execution
            .caps
            .iter()
            .find(|c| c.cap == cap)
            .map(|c| c.status)
    };
    assert_eq!(status(Cap::Memory), Some(CapStatus::Enforced));
    assert_eq!(status(Cap::CpuTime), Some(CapStatus::NotEnforced));
    assert_eq!(r.work_path, Path::new("/scratch/work"));
    assert!(labelled(&id).is_empty(), "the container outlived the run");
    assert!(empty_dir(&root), "scratch outlived the run");
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        "host-marker-bytes"
    );
}

#[test]
fn isolated_env_is_exactly_the_allowlist_on_every_image() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    for (n, image) in [BUSYBOX, PYTHON, NODE].iter().enumerate() {
        let id = run_id(&format!("env{n}"));
        let r = execute(
            &iso_on(image, "env; echo uid=$(id -u); pwd"),
            &ctx(tmp.path(), &id),
        );
        assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
        let out = text(&r);
        let mut names: Vec<&str> = out
            .lines()
            .filter_map(|l| l.split_once('=').map(|p| p.0))
            .collect();
        names.sort();
        names.dedup();
        for name in names {
            let known = [
                "HOME",
                "LANG",
                "PATH",
                "TMPDIR",
                "XDG_CACHE_HOME",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_RUNTIME_DIR",
                "XDG_STATE_HOME",
                "PWD",
                "SHLVL",
                "OLDPWD",
                "_",
                "uid",
            ];
            assert!(
                known.contains(&name),
                "{name} leaked from the image on {}: {out}",
                image.reference
            );
        }
        assert!(
            out.lines()
                .any(|l| l == "LANG=C" || l == "PATH=/usr/bin:/bin"),
            "{out}"
        );
        assert!(
            out.lines().any(|l| l == "uid=65534") && out.lines().any(|l| l == "/scratch/work"),
            "{out}"
        );
        assert!(labelled(&id).is_empty());
    }
    assert!(empty_dir(tmp.path()));
}

#[test]
fn isolated_observer_polls_after_start() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("polls");
    let spy = Arc::new(Spy {
        release: true,
        ..Spy::default()
    });
    let mut ctx = ctx(tmp.path(), &id);
    ctx.observer = Some(spy.clone());
    let r = execute(&iso(&format!("{UNTIL_POLLED}; echo done")), &ctx);
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
    assert_eq!(String::from_utf8_lossy(&r.stdout), "done\n");
    let events = spy.events();
    assert_eq!(&events[..2], ["start", "container"], "{events:?}");
    assert_eq!(events.last().map(String::as_str), Some("end"));
    assert!(events.iter().any(|e| e == "poll"), "{events:?}");
    let running = spy.running.lock().unwrap().clone();
    assert!(
        !running.is_empty() && running.iter().all(|s| s == "true"),
        "polls fire while the container runs: {running:?}"
    );
    let start = spy.starts.lock().unwrap()[0].clone();
    assert_eq!(start.run_id, id);
    assert_eq!(start.tier, Tier::Isolated);
    assert_eq!(
        start.container.as_deref(),
        Some(format!("bh-{id}").as_str())
    );
    assert_eq!(
        start.label.as_deref(),
        Some(format!("blindhunk.run={id}").as_str())
    );
    assert_eq!(spy.containers.lock().unwrap().len(), 1);
    assert!(labelled(&id).is_empty());
}

/// A docker program that logs one line per call (arguments joined by 0x1f), then runs the real
/// docker, or `body` instead when given.
fn logging_docker(dir: &Path, log: &Path, body: &str) -> PathBuf {
    let head = format!(
        "IFS=$(printf '\\037')\nprintf '%s\\n' \"$*\" >> '{}'\n",
        log.display()
    );
    script(&dir.join("docker"), &format!("{head}{body}"))
}

fn calls(log: &Path) -> Vec<Vec<String>> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|l| l.split('\x1f').map(String::from).collect())
        .collect()
}

#[test]
fn capability_failures_refuse_isolation_unavailable() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let backend_remedy =
        format!("install or start Docker so that docker version succeeds, then run {REMEDY}");
    let check = |name: &str, r: &RunResult, rows: &[(&str, bool)]| {
        let found = refusal(r);
        assert_eq!(found.code, RefusalCode::IsolationUnavailable, "{name}");
        let recorded = r.execution.capability_check.as_ref().expect(name);
        assert!(!recorded.passed, "{name}");
        let got: Vec<(&str, bool)> = recorded
            .checks
            .iter()
            .map(|c| (c.name.as_str(), c.ok))
            .collect();
        assert_eq!(got, rows, "{name}");
        assert!(
            found.diagnostics[0].starts_with(rows.last().unwrap().0),
            "{name}: {:?}",
            found.diagnostics
        );
        assert_eq!(r.execution.refusals, std::slice::from_ref(found), "{name}");
    };
    let run = |case: &str, program: &Path, plan: &Plan| {
        let root = dir_in(tmp.path(), case);
        let id = run_id(case);
        let mut ctx = ctx(&root, &id);
        ctx.docker.program = program.to_path_buf();
        let r = execute(plan, &ctx);
        assert!(labelled(&id).is_empty(), "{case}: a container exists");
        assert!(empty_dir(&root), "{case}: scratch exists");
        r
    };

    // The docker binary is missing.
    let r = run("missing", Path::new("/nonexistent/docker"), &iso("true"));
    assert_eq!(refusal(&r).remedy, backend_remedy);
    check("missing", &r, &[("docker", false)]);

    // `docker version` fails: the fake is called once, with `version` only.
    let log = tmp.path().join("fail.log");
    let fake = logging_docker(
        tmp.path(),
        &log,
        "case \"$1\" in version) echo 'Cannot connect to the Docker daemon' >&2; exit 1;; esac\nexit 0\n",
    );
    let r = run("version", &fake, &iso("true"));
    assert_eq!(refusal(&r).remedy, backend_remedy);
    check("version", &r, &[("docker", false)]);
    assert!(
        refusal(&r).diagnostics[0].contains("Cannot connect"),
        "{:?}",
        refusal(&r).diagnostics
    );
    let seen = calls(&log);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0][0], "version");

    // The image is absent locally: the remedy is the mapping's alone, and nothing is created.
    let log = tmp.path().join("image.log");
    let wrapper = logging_docker(&dir_in(tmp.path(), "w1"), &log, "exec docker \"$@\"\n");
    let mut plan = iso("true");
    plan.mapping.image = Some(ImageRef(format!(
        "docker.io/library/busybox:1.37@sha256:{}",
        "0".repeat(64)
    )));
    let r = run("image", &wrapper, &plan);
    assert_eq!(refusal(&r).remedy, REMEDY);
    check("image", &r, &[("docker", true), ("image", false)]);
    assert!(
        calls(&log)
            .iter()
            .all(|c| c[0] != "create" && c[0] != "run"),
        "{:?}",
        calls(&log)
    );

    // An image that is not digest-pinned is refused the same way, before any docker call but version.
    let mut plan = iso("true");
    plan.mapping.image = Some(ImageRef("busybox:latest".into()));
    let r = run("unpinned", &wrapper, &plan);
    assert_eq!(refusal(&r).remedy, REMEDY);
    check("unpinned", &r, &[("docker", true), ("image", false)]);

    // Prepared dependencies are absent: the stamp is missing from `mapping.deps`.
    let log = tmp.path().join("deps.log");
    let wrapper = logging_docker(&dir_in(tmp.path(), "w2"), &log, "exec docker \"$@\"\n");
    let deps = dir_in(tmp.path(), "deps");
    let mut plan = iso("ls -A /deps; echo x > /deps/y 2>/dev/null && echo deps=rw || echo deps=ro");
    plan.mapping.deps = Some(deps.clone());
    let r = run("deps", &wrapper, &plan);
    assert_eq!(refusal(&r).remedy, REMEDY);
    check(
        "deps",
        &r,
        &[("docker", true), ("image", true), ("deps", false)],
    );
    assert!(
        calls(&log)
            .iter()
            .all(|c| c[0] != "create" && c[0] != "run"),
        "{:?}",
        calls(&log)
    );

    // With the stamp the same plan runs, and the dependencies are mounted read-only.
    std::fs::write(deps.join(".blindhunk-prepared"), "stamp").unwrap();
    let id = run_id("deps-ok");
    let r = execute(&plan, &ctx(&dir_in(tmp.path(), "ok"), &id));
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
    assert_eq!(
        String::from_utf8_lossy(&r.stdout),
        ".blindhunk-prepared\ndeps=ro\n"
    );
    assert!(labelled(&id).is_empty());

    // The daemon itself reports the dependencies of a `Run` plan as read-only.
    let spy = Arc::new(Spy {
        release: true,
        ..Spy::default()
    });
    let mut held = ctx(&dir_in(tmp.path(), "held"), &run_id("deps-held"));
    held.observer = Some(spy.clone());
    let mut long = iso(UNTIL_POLLED);
    long.mapping.deps = Some(deps.clone());
    assert_eq!(execute(&long, &held).termination, Termination::Exited(0));
    let inspect = spy.inspect.lock().unwrap().clone().expect("inspected");
    let mounts = inspect["Mounts"].as_array().unwrap();
    let mount = mounts.iter().find(|m| m["Destination"] == "/deps");
    assert_eq!(mount.expect("/deps mounted")["RW"], false);

    // A mapping without an image is refused too.
    let mut plan = iso("true");
    plan.mapping.image = None;
    let r = run("noimage", &wrapper, &plan);
    assert_eq!(refusal(&r).remedy, REMEDY);
}

#[test]
fn isolated_stuck_child_container_removed() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("stuck");
    let mut stuck = iso(
        "trap '' TERM\nsetsid sh -c 'trap \"\" TERM; echo grandchild; while :; do sleep 1; done' &\nwhile :; do sleep 1; done",
    );
    // Time enough on a slow machine for the grandchild to print before the cap.
    stuck.caps.wall_time = Duration::from_secs(10);
    let r = execute(&stuck, &ctx(tmp.path(), &id));
    assert_eq!(r.termination, Termination::Timeout, "{}", text(&r));
    // Its line is in the run's output, so the grandchild ran before the wall cap ended the run.
    assert_eq!(String::from_utf8_lossy(&r.stdout), "grandchild\n");
    assert!(
        labelled(&id).is_empty(),
        "the container survived the timeout"
    );
    assert!(
        survivors(&format!("bh-{id}")).is_empty(),
        "a docker client survived"
    );
    assert!(empty_dir(tmp.path()));
}

#[test]
fn isolated_cancel_and_panic_remove_the_container() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("cancel");
    let mut ctx_c = ctx(tmp.path(), &id);
    // At the first poll, so the cancel cannot hit `docker create`, whose container may land late.
    let ending = Arc::new(Ending::default());
    ctx_c.observer = Some(ending.clone());
    ctx_c.cancel = Arc::new(move || ending.polled.lock().unwrap().is_some());
    let r = execute(&iso("sleep 90"), &ctx_c);
    assert_eq!(r.termination, Termination::Cancelled, "{}", text(&r));
    assert!(labelled(&id).is_empty());

    let id = run_id("panic");
    let spy = Arc::new(Spy {
        panic_at: Some(3),
        ..Spy::default()
    });
    let mut ctx_p = ctx(tmp.path(), &id);
    ctx_p.observer = Some(spy.clone());
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute(&iso("sleep 90"), &ctx_p)
    }));
    assert!(caught.is_err(), "the observer panic must propagate");
    assert!(labelled(&id).is_empty(), "a panic left the container");
    assert!(
        survivors(&format!("bh-{id}")).is_empty(),
        "a docker client survived the panic"
    );
    assert!(empty_dir(tmp.path()), "a panic left scratch");
}

#[test]
fn isolated_artifacts_collected_without_following_symlinks() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let root = dir_in(tmp.path(), "temp");
    let host = dir_in(tmp.path(), "host");
    let secret = host.join("secret");
    std::fs::write(&secret, "host-secret-bytes").unwrap();
    std::fs::write(host.join("seed"), "seed-bytes").unwrap();
    symlink(&secret, host.join("linked-input")).unwrap();
    let before = std::fs::read(&secret).unwrap();
    let id = run_id("artifacts");
    let mut plan = iso(&format!(
        "mkdir -p d; echo ok > ok.txt; echo deep > d/deep.txt\n\
         ln -s {} link; ln -s /inputs dirlink; ln -s /inputs/seed seedlink",
        secret.display()
    ));
    plan.inputs = vec![
        Input {
            rel: "seed".into(),
            root: host.clone(),
            source: host.join("seed"),
        },
        Input {
            rel: "up/../escape".into(),
            root: host.clone(),
            source: host.join("seed"),
        },
        Input {
            rel: "../escape".into(),
            root: host.clone(),
            source: host.join("seed"),
        },
        Input {
            rel: "linked".into(),
            root: host.clone(),
            source: host.join("linked-input"),
        },
    ];
    plan.artifacts = [
        "ok.txt",
        "d/deep.txt",
        "link",
        "dirlink/seed",
        "seedlink",
        "../escape",
        "/etc/passwd",
        "missing.txt",
    ]
    .map(PathBuf::from)
    .to_vec();
    let r = execute(&plan, &ctx(&root, &id));
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
    let got: Vec<(String, String)> = r
        .artifacts
        .iter()
        .map(|a| {
            (
                a.rel.display().to_string(),
                String::from_utf8_lossy(&a.bytes).into_owned(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("ok.txt".into(), "ok\n".into()),
            ("d/deep.txt".into(), "deep\n".into())
        ]
    );
    let refused: Vec<(String, &str)> = r
        .refused_artifacts
        .iter()
        .map(|s| (s.rel.display().to_string(), s.reason.as_str()))
        .collect();
    assert_eq!(
        refused,
        [
            ("link".to_string(), "symlink"),
            ("dirlink/seed".to_string(), "symlink"),
            ("seedlink".to_string(), "symlink"),
            ("../escape".to_string(), "path leaves the work directory"),
            ("/etc/passwd".to_string(), "path leaves the work directory"),
        ]
    );
    let skipped: Vec<&str> = r
        .skipped_inputs
        .iter()
        .map(|s| s.rel.to_str().unwrap())
        .collect();
    assert_eq!(skipped, ["up/../escape", "../escape", "linked"]);
    assert_eq!(
        std::fs::read(&secret).unwrap(),
        before,
        "the host file changed"
    );
    assert!(labelled(&id).is_empty());
    assert!(empty_dir(&root));

    // An artifact over the byte cap is refused, not truncated.
    let id = run_id("artifact-caps");
    let mut capped = iso("echo 0123456789 > big.txt; echo 1 > a; echo 2 > b");
    capped.artifacts = ["big.txt", "a", "b"].map(PathBuf::from).to_vec();
    capped.caps.artifact_bytes = 8;
    capped.caps.artifact_count = 1;
    let r = execute(&capped, &ctx(&root, &id));
    assert_eq!(r.termination, Termination::CapExceeded(Cap::ArtifactBytes));
    let refused: Vec<(String, &str)> = r
        .refused_artifacts
        .iter()
        .map(|s| (s.rel.display().to_string(), s.reason.as_str()))
        .collect();
    assert!(r.artifacts.is_empty(), "{refused:?}");
    let after = "not collected: an artifact cap ended collection";
    assert_eq!(
        refused,
        [
            ("big.txt".to_string(), "artifact bytes cap exceeded"),
            ("a".to_string(), after),
            ("b".to_string(), after)
        ]
    );
    assert!(labelled(&id).is_empty());

    let id = run_id("artifact-count");
    capped.artifacts = ["a", "b", "big.txt"].map(PathBuf::from).to_vec();
    let r = execute(&capped, &ctx(&root, &id));
    assert_eq!(r.termination, Termination::CapExceeded(Cap::ArtifactCount));
    let refused: Vec<(String, &str)> = r
        .refused_artifacts
        .iter()
        .map(|s| (s.rel.display().to_string(), s.reason.as_str()))
        .collect();
    assert_eq!(
        refused,
        [
            ("b".to_string(), "artifact count cap exceeded"),
            ("big.txt".to_string(), after)
        ]
    );
    assert!(labelled(&id).is_empty());
}

#[test]
fn docker_argv_never_pulls_or_privileges() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("argv");
    let log = tmp.path().join("argv.log");
    let wrapper = logging_docker(&dir_in(tmp.path(), "w"), &log, "exec docker \"$@\"\n");
    let temp = dir_in(tmp.path(), "temp");
    let mut ctx = ctx(&temp, &id);
    ctx.docker.program = wrapper;
    let mut plan = iso("echo hi");
    plan.artifacts = vec!["nothing".into()];
    let r = execute(&plan, &ctx);
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
    let seen = calls(&log);
    let verbs: Vec<&str> = seen.iter().map(|c| c[0].as_str()).collect();
    let at = |verb: &str| verbs.iter().position(|v| *v == verb);
    assert_eq!(verbs[0], "version", "{seen:?}");
    assert_eq!(verbs.iter().filter(|v| **v == "create").count(), 1);
    assert!(
        at("create") < at("start") && at("start") < at("exec"),
        "{seen:?}"
    );
    assert!(at("rm").is_some() && !verbs.iter().any(|v| *v == "run" || *v == "pull"));
    let home = std::env::var("HOME").unwrap_or_default();
    for arg in seen.iter().flatten() {
        assert!(arg != "pull" && arg != "-v" && arg != "--volume", "{arg}");
        assert!(
            !arg.contains("--privileged") && !arg.contains("--rm") && !arg.contains("/var/run"),
            "{arg}"
        );
        assert!(
            home.is_empty() || temp.starts_with(&home) || !arg.contains(&home),
            "{arg} holds the home directory"
        );
        assert!(!arg.contains(".sock"), "{arg}");
    }
    let create = &seen[at("create").unwrap()];
    for pair in [
        ["--network", "none"],
        ["--cap-drop", "ALL"],
        ["--security-opt", "no-new-privileges"],
        ["--user", "65534:65534"],
        ["--entrypoint", "/bin/sleep"],
        ["--pull", "never"],
    ] {
        assert!(
            create.windows(2).any(|w| w == pair),
            "{pair:?} missing: {create:?}"
        );
    }
    assert!(create.iter().any(|a| a == "--read-only") && create.iter().any(|a| a == "--init"));
    assert!(
        create.contains(&format!("blindhunk.run={id}")) && create.contains(&format!("bh-{id}"))
    );
    assert!(create.contains(&BUSYBOX.reference.to_string()));
    assert!(labelled(&id).is_empty());
}

#[test]
fn prepare_plan_runs_with_bridge_network_rw_deps_and_ro_lock() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let root = dir_in(tmp.path(), "temp");
    let deps = dir_in(tmp.path(), "deps");
    let host = dir_in(tmp.path(), "host");
    std::fs::write(host.join("requirements.txt"), "lock-bytes\n").unwrap();
    let (uid, gid) = {
        let meta = std::fs::metadata(&deps).unwrap();
        (meta.uid(), meta.gid())
    };
    let (want_uid, want_gid) = if uid == 0 { (65534, 65534) } else { (uid, gid) };
    let gw = gateway();
    let listener = Listener::bind(&gw);
    let id = run_id("prepare");
    let script = format!(
        "nc -w 2 {gw} {} </dev/null >/dev/null 2>&1 && echo tcp=OPEN || echo tcp=fail\n\
         echo installed > out.txt && echo deps=rw || echo deps=ro\n\
         echo x > /lock/y 2>/dev/null && echo lock=rw || echo lock=ro\n\
         cat /lock/requirements.txt\n\
         echo t > /tmp/t && echo tmp=rw || echo tmp=ro\n\
         echo x > /etc/z 2>/dev/null && echo rootfs=rw || echo rootfs=ro\n\
         echo uid=$(id -u) gid=$(id -g) home=$HOME\n\
         pwd\n\
         {UNTIL_POLLED}",
        listener.port
    );
    let mut prepare = iso(&script);
    prepare.kind = PlanKind::Prepare;
    prepare.mapping.deps = Some(deps.clone());
    prepare.inputs = vec![Input {
        rel: "requirements.txt".into(),
        root: host.clone(),
        source: host.join("requirements.txt"),
    }];
    let spy = Arc::new(Spy {
        release: true,
        ..Spy::default()
    });
    let mut ctx_p = ctx(&root, &id);
    ctx_p.observer = Some(spy.clone());
    let r = execute(&prepare, &ctx_p);
    assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
    let out = text(&r);
    for line in [
        "tcp=OPEN",
        "deps=rw",
        "lock=ro",
        "lock-bytes",
        "tmp=rw",
        "rootfs=ro",
        &format!("uid={want_uid} gid={want_gid} home=/tmp/home"),
        "/deps",
    ] {
        assert!(out.lines().any(|l| l == line), "missing {line}: {out}");
    }
    assert_eq!(listener.settled_hits(), 1);
    assert_eq!(
        std::fs::read_to_string(deps.join("out.txt")).unwrap(),
        "installed\n"
    );
    assert_eq!(
        std::fs::metadata(deps.join("out.txt")).unwrap().uid(),
        want_uid
    );
    assert_eq!(r.work_path, Path::new("/deps"));
    assert!(
        empty_dir(&root),
        "the installed bytes or the lock copy landed outside /deps"
    );
    assert!(labelled(&id).is_empty());

    let inspect = spy
        .inspect
        .lock()
        .unwrap()
        .clone()
        .expect("inspect captured at the first poll");
    let host_config = &inspect["HostConfig"];
    assert_eq!(host_config["NetworkMode"], "bridge");
    assert_eq!(host_config["Privileged"], false);
    assert_eq!(host_config["CapDrop"], serde_json::json!(["ALL"]));
    assert_eq!(host_config["ReadonlyRootfs"], true);
    assert_eq!(
        host_config["SecurityOpt"],
        serde_json::json!(["no-new-privileges"])
    );
    assert!(
        host_config["Tmpfs"]
            .as_object()
            .unwrap()
            .contains_key("/tmp")
    );
    assert_eq!(
        inspect["Config"]["User"],
        format!("{want_uid}:{want_gid}").as_str()
    );
    let mut mounts: Vec<(&str, bool)> = inspect["Mounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["Destination"].as_str().unwrap(),
                m["RW"].as_bool().unwrap(),
            )
        })
        .collect();
    mounts.sort();
    assert_eq!(mounts, [("/deps", true), ("/lock", false)]);

    // A preparation plan without an output directory is refused before anything is created.
    let id = run_id("prepare-none");
    let mut none = prepare.clone();
    none.mapping.deps = None;
    let r = execute(&none, &ctx(&root, &id));
    assert_eq!(refusal(&r).code, RefusalCode::IsolationUnavailable);
    assert_eq!(refusal(&r).remedy, REMEDY);
    assert!(labelled(&id).is_empty());
}

#[cfg(feature = "test-hooks")]
/// Removes test-created containers by id, even on a failure.
struct RemoveIds(Vec<String>);

#[cfg(feature = "test-hooks")]
impl Drop for RemoveIds {
    fn drop(&mut self) {
        for id in &self.0 {
            support::remove_container(id);
        }
    }
}

#[cfg(feature = "test-hooks")]
fn exists(id: &str) -> bool {
    !docker(&["ps", "-aq", "--no-trunc", "--filter", &format!("id={id}")]).is_empty()
}

#[cfg(feature = "test-hooks")]
#[test]
fn remove_by_label_leaves_other_runs_and_unlabelled_containers() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("bystanders");
    let create = |label: Option<String>| {
        let mut args = vec!["create".to_string(), "--pull".into(), "never".into()];
        args.extend(label.into_iter().flat_map(|l| ["--label".to_string(), l]));
        args.extend([
            BUSYBOX.reference.into(),
            "/bin/sleep".into(),
            "infinity".into(),
        ]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        docker(&args)
    };
    let target = create(Some(format!("blindhunk.run={id}")));
    let others = [
        create(Some(format!("blindhunk.run={id}-other"))),
        create(Some(format!("blindhunk.run={id}x"))),
        create(Some("blindhunk.owner=1-2".into())),
        create(None),
    ];
    let _cleanup = RemoveIds(
        std::iter::once(target.clone())
            .chain(others.clone())
            .collect(),
    );
    assert!(exists(&target) && others.iter().all(|o| exists(o)));
    blindhunk_runner::oci::remove_by_label(&ctx(tmp.path(), &id), &id).unwrap();
    assert!(!exists(&target), "the labelled container survived");
    for other in &others {
        assert!(exists(other), "a bystander was removed");
    }
}

#[test]
fn isolated_long_artifact_paths_are_collected() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    // 120 bytes, then 300: past ustar's 100-byte name field, so tar writes a prefix, a GNU
    // longname or a pax header depending on the image.
    let long = format!("{}/{}", "a".repeat(60), "b".repeat(59));
    let longer = format!("{}/{}/{}", "c".repeat(100), "d".repeat(100), "e".repeat(98));
    for (n, image) in [BUSYBOX, PYTHON].iter().enumerate() {
        let id = run_id(&format!("long{n}"));
        let mut plan = iso_on(
            image,
            &format!(
                "mkdir -p {} {}; echo long > {long}; echo longer > {longer}; echo short > short.txt",
                long.rsplit_once('/').unwrap().0,
                longer.rsplit_once('/').unwrap().0
            ),
        );
        plan.artifacts = [long.as_str(), longer.as_str(), "short.txt"]
            .map(PathBuf::from)
            .to_vec();
        let r = execute(&plan, &ctx(tmp.path(), &id));
        assert_eq!(r.termination, Termination::Exited(0), "{}", text(&r));
        let got: Vec<(String, String)> = r
            .artifacts
            .iter()
            .map(|a| {
                (
                    a.rel.display().to_string(),
                    String::from_utf8_lossy(&a.bytes).into_owned(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (long.clone(), "long\n".to_string()),
                (longer.clone(), "longer\n".to_string()),
                ("short.txt".to_string(), "short\n".to_string())
            ],
            "{}: refused {:?}",
            image.reference,
            r.refused_artifacts
        );
        assert!(r.refused_artifacts.is_empty(), "{:?}", r.refused_artifacts);
        assert!(labelled(&id).is_empty());
    }
}

#[test]
fn one_oversize_artifact_ends_the_run_as_artifact_bytes() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("oversize");
    let mut plan =
        iso("head -c 3000000 /dev/zero > big.bin; echo small > small.txt; echo after > after.txt");
    plan.artifacts = ["big.bin", "small.txt", "after.txt"]
        .map(PathBuf::from)
        .to_vec();
    plan.caps.artifact_bytes = 1 << 20;
    let r = execute(&plan, &ctx(tmp.path(), &id));
    assert_eq!(
        r.termination,
        Termination::CapExceeded(Cap::ArtifactBytes),
        "{}",
        text(&r)
    );
    assert!(r.artifacts.is_empty(), "a capped run keeps no artifacts");
    let refused: Vec<(&str, &str)> = r
        .refused_artifacts
        .iter()
        .map(|s| (s.rel.to_str().unwrap(), s.reason.as_str()))
        .collect();
    let after = "not collected: an artifact cap ended collection";
    assert_eq!(
        refused,
        [
            ("big.bin", "artifact bytes cap exceeded"),
            ("small.txt", after),
            ("after.txt", after)
        ]
    );
    assert!(labelled(&id).is_empty());
}

#[test]
fn a_failed_removal_does_not_hide_why_the_run_failed() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("rmfail-mkdir");
    let _cleanup = Labelled(id.clone());
    let broken = script(
        &dir_in(tmp.path(), "bin").join("docker"),
        "case \"$1\" in exec) echo 'no mkdir' >&2; exit 1;; rm) echo 'rm broke' >&2; exit 1;; esac\nexec docker \"$@\"\n",
    );
    let r = execute(
        &iso("true"),
        &ctx_with(&dir_in(tmp.path(), "temp"), &id, broken),
    );
    let Termination::Error(message) = &r.termination else {
        panic!("{:?}", r.termination);
    };
    for part in [
        &format!("cannot remove the container bh-{id}:"),
        "cannot prepare the container",
        "no mkdir",
    ] {
        assert!(message.contains(part), "lacks {part}: {message}");
    }
}

#[test]
fn a_failed_late_create_sweep_keeps_the_refusal_diagnostics() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("late-listing");
    let _cleanup = Labelled(id.clone());
    let once = tmp.path().join("listed");
    let body = format!(
        "case \"$1\" in create) echo 'create broke' >&2; exit 1;; ps) [ -e {once} ] || {{ : > {once}; echo 'ps broke' >&2; exit 1; }};; esac\nexec docker \"$@\"\n",
        once = once.display()
    );
    let broken = script(&dir_in(tmp.path(), "bin").join("docker"), &body);
    let r = execute(
        &iso("true"),
        &ctx_with(&dir_in(tmp.path(), "temp"), &id, broken),
    );
    let Termination::Error(message) = &r.termination else {
        panic!("{:?}", r.termination);
    };
    for part in [
        &format!("cannot remove a container the failed create left (bh-{id}):"),
        "ps broke",
        "create broke",
    ] {
        assert!(message.contains(part), "lacks {part}: {message}");
    }
}

#[test]
fn failed_removal_on_a_refusal_path_is_an_error() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let exec_real = "exec docker \"$@\"\n";
    // Each case refuses after the container exists: `start` fails, or `inspect` shows a container
    // that is not the sandbox. With `rm` broken the container stays, and that is an error.
    let cases = [
        (
            "start",
            "case \"$1\" in start) echo 'start refused' >&2; exit 1;; esac\n",
            "start",
        ),
        (
            "inspect",
            "case \"$1\" in inspect) echo '[{}]'; exit 0;; esac\n",
            "container",
        ),
    ];
    for (name, refuse, row) in cases {
        let dir = dir_in(tmp.path(), name);
        let log = dir.join("log");
        let broken =
            format!("{refuse}case \"$1\" in rm) echo 'rm broke' >&2; exit 1;; esac\n{exec_real}");
        let id = run_id(&format!("rmfail-{name}"));
        let _cleanup = Labelled(id.clone());
        let mut ctx = ctx(&dir_in(&dir, "temp"), &id);
        ctx.docker.program = logging_docker(&dir_in(&dir, "bin"), &log, &broken);
        let r = execute(&iso("true"), &ctx);
        let Termination::Error(message) = &r.termination else {
            panic!("{name}: {:?}", r.termination);
        };
        assert!(
            message.contains(&format!("cannot remove the container bh-{id}:")),
            "{name}: {message}"
        );
        assert!(
            message.contains(row),
            "{name}: the refusal is named: {message}"
        );
        let recorded = r.execution.capability_check.as_ref().unwrap();
        assert!(!recorded.passed, "{name}");
        assert!(
            recorded.checks.iter().any(|c| c.name == row && !c.ok),
            "{name}"
        );
        assert!(
            !labelled(&id).is_empty(),
            "{name}: the fake `rm` should have left it"
        );

        // With removal working the same refusal stays a refusal and the container is gone.
        let id = run_id(&format!("rmok-{name}"));
        let ctx = ctx_with(
            &dir_in(&dir, "temp2"),
            &id,
            logging_docker(&dir_in(&dir, "bin2"), &log, &format!("{refuse}{exec_real}")),
        );
        let r = execute(&iso("true"), &ctx);
        assert_eq!(
            refusal(&r).code,
            RefusalCode::IsolationUnavailable,
            "{name}"
        );
        assert!(labelled(&id).is_empty(), "{name}");
    }
}

fn ctx_with(root: &Path, id: &str, program: PathBuf) -> Context {
    let mut ctx = ctx(root, id);
    ctx.docker.program = program;
    ctx
}

/// DEC-040: the default rate follows a daemon with fewer than 2 CPUs; an explicit one is passed
/// as given, for docker to refuse.
#[test]
fn the_default_cpu_rate_follows_the_daemon_cpu_count() {
    let tmp = tempfile::tempdir().unwrap();
    let (log, made) = (tmp.path().join("log"), tmp.path().join("made"));
    // The run is cancelled once the container is looked at, so its caps are reported.
    let fake = logging_docker(
        tmp.path(),
        &log,
        &format!(
            "case \"$1\" in info) echo 1;; create) echo {};; inspect) : > {};; *) echo x;; esac\n",
            "a".repeat(64),
            made.display()
        ),
    );
    let id = run_id("one-cpu");
    let mut ctx = ctx_with(&dir_in(tmp.path(), "temp"), &id, fake);
    let marker = made.clone();
    ctx.cancel = Arc::new(move || marker.exists());
    let rate = |plan: &Plan| {
        let _ = (std::fs::remove_file(&made), std::fs::remove_file(&log));
        let r = execute(plan, &ctx);
        assert_eq!(r.termination, Termination::Cancelled);
        let seen = calls(&log);
        let create = seen.iter().find(|c| c[0] == "create").unwrap();
        let at = create.iter().position(|a| a == "--cpus").unwrap();
        let cap = r.execution.caps.iter().find(|c| c.cap == Cap::CpuRate);
        (create[at + 1].clone(), cap.unwrap().limit)
    };
    assert_eq!(rate(&iso("true")), ("1".to_string(), 1));
    let mut explicit = iso("true");
    explicit.caps.cpu_rate = Some(2);
    assert_eq!(rate(&explicit), ("2".to_string(), 2));
    assert!(calls(&log).iter().all(|c| c[0] != "info"));
}

#[test]
fn cancel_interrupts_a_hung_setup_call() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("setup-cancel");
    let _cleanup = Labelled(id.clone());
    let marker = format!("60.{}", std::process::id());
    let started = tmp.path().join("started");
    let body = format!(
        "case \"$1\" in inspect) : > '{}'; exec sleep {marker};; esac\nexec docker \"$@\"\n",
        started.display()
    );
    let hung = script(&dir_in(tmp.path(), "bin").join("docker"), &body);
    let mut ctx = ctx_with(&dir_in(tmp.path(), "temp"), &id, hung);
    // Cancelled once the hung call is under way: a timer could hit `docker create` instead.
    ctx.cancel = Arc::new(move || started.exists());
    let r = execute(&iso("true"), &ctx);
    assert_eq!(r.termination, Termination::Cancelled, "{}", text(&r));
    assert!(
        survivors(&marker).is_empty(),
        "the hung docker call was not killed"
    );
    assert!(labelled(&id).is_empty());
    assert!(empty_dir(tmp.path().join("temp").as_path()));
}

#[test]
fn a_create_that_lands_after_the_call_failed_is_removed() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("late-create");
    let _cleanup = Labelled(id.clone());
    // The call fails at once (and the cancel arrives with it). The daemon-side create lands after
    // the second sweep that follows has listed nothing. The container is made beforehand and only
    // hidden until then, so a slow `docker create` cannot eat the cleanup deadline.
    let (failed, first, landed) = (
        tmp.path().join("failed"),
        tmp.path().join("first"),
        tmp.path().join("landed"),
    );
    let label = format!("blindhunk.run={id}");
    let made = std::process::Command::new("docker")
        .args(["create", "--pull", "never", "--label", &label])
        .args([BUSYBOX.reference, "true"])
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let late = script(
        &dir_in(tmp.path(), "bin").join("docker"),
        &format!(
            "case \"$1\" in\ncreate) : > {failed}; exit 1;;\nps) if [ -e {failed} ] && [ ! -e {landed} ]; then\n    mkdir {first} 2>/dev/null || : > {landed}\n    exit 0\n  fi;;\nesac\nexec docker \"$@\"\n",
            failed = failed.display(),
            first = first.display(),
            landed = landed.display()
        ),
    );
    let mut ctx = ctx_with(&dir_in(tmp.path(), "temp"), &id, late);
    ctx.cancel = Arc::new(move || failed.exists());
    let r = execute(&iso("true"), &ctx);
    assert_eq!(r.termination, Termination::Cancelled, "{}", text(&r));
    assert!(landed.exists(), "the late create never landed");
    assert!(labelled(&id).is_empty(), "a late create leaked a container");
    assert!(empty_dir(tmp.path().join("temp").as_path()));
}

/// Notes when the run was first polled and whether it was reported as over.
#[derive(Default)]
struct Ending {
    cancel: AtomicBool,
    raise_on_start: bool,
    polled: Mutex<Option<std::time::Instant>>,
    ended: AtomicBool,
}

impl RunObserver for Ending {
    fn on_start(&self, _: &Start) -> io::Result<()> {
        if self.raise_on_start {
            self.cancel.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
    fn on_poll(&self, _: u64) {
        let mut polled = self.polled.lock().unwrap();
        polled.get_or_insert_with(std::time::Instant::now);
    }
    fn on_end(&self) {
        self.ended.store(true, Ordering::SeqCst);
    }
}

#[test]
fn cleanup_after_a_cancel_or_timeout_shares_one_deadline() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    // A removal and a listing that outlast the deadline, ended by a cancel, the wall time and a
    // cap. A wrapper that does not `exec` leaves a process holding the output pipes once it is
    // killed, and a listing whose pipe stays held was never read to its end: it shows nothing.
    let (cancel, wall) = (Termination::Cancelled, Termination::Timeout);
    let cap = Termination::CapExceeded(Cap::Stdout);
    let late_df = Termination::CapExceeded(Cap::ScratchBytes);
    let late_tar = Termination::CapExceeded(Cap::ArtifactBytes);
    let hung = "exec sleep 20";
    // Holds the listing's pipes for as long as the test's directory is there.
    let held = format!(
        "while [ -d '{}' ]; do sleep 0.1; done & exit 0",
        tmp.path().display()
    );
    for (tag, hangs, body, exec, ends) in [
        ("cancel-rm", "rm", hung, "exec ", &cancel),
        ("cancel-ps", "ps", hung, "exec ", &cancel),
        ("timeout-rm", "rm", hung, "exec ", &wall),
        ("cap-rm", "rm", hung, "exec ", &cap),
        // Found only once the plan has exited, by `df` and by the collection.
        ("late-df-rm", "rm", hung, "exec ", &late_df),
        ("late-tar-rm", "rm", hung, "exec ", &late_tar),
        ("cancel-wrapped", "rm", "sleep 20; exit 1", "", &cancel),
        ("cancel-unread", "ps", &held, "exec ", &cancel),
    ] {
        let id = run_id(tag);
        let _cleanup = Labelled(id.clone());
        let calls = tmp.path().join(format!("{tag}-calls"));
        let collected = tmp.path().join(format!("{tag}-collected"));
        let slow = script(
            &dir_in(tmp.path(), &format!("bin-{tag}")).join("docker"),
            &format!(
                "case \"$1\" in {hangs}) echo >> '{}'; {body};; esac\n\
                 case \"$*\" in *' -cf - '*) docker \"$@\"; rc=$?; : > '{}'; exit $rc;; esac\n\
                 {exec}docker \"$@\"\n",
                calls.display(),
                collected.display()
            ),
        );
        let ending = Arc::new(Ending::default());
        let mut ctx = ctx_with(&dir_in(tmp.path(), tag), &id, slow);
        ctx.observer = Some(ending.clone());
        ctx.cancel_cleanup = Context::default().cancel_cleanup;
        ctx.docker.limit = Context::default().docker.limit;
        let raised: Arc<Mutex<Option<std::time::Instant>>> = Arc::default();
        let (seen, at, due) = (ending.clone(), raised.clone(), *ends == cancel);
        ctx.cancel = Arc::new(move || {
            let due = due && seen.polled.lock().unwrap().is_some();
            if due {
                at.lock()
                    .unwrap()
                    .get_or_insert_with(std::time::Instant::now);
            }
            due
        });
        let mut plan = iso(if *ends == cap {
            "sleep 1; yes"
        } else if *ends == late_df {
            "sleep 1; dd if=/dev/zero of=big bs=1k count=4096"
        } else if *ends == late_tar {
            "sleep 1; echo 0123456789 > big"
        } else {
            "sleep 90"
        });
        if *ends == late_df {
            plan.caps.scratch_bytes = 1 << 20;
        }
        if *ends == late_tar {
            plan.caps.artifact_bytes = 8;
            plan.artifacts = vec!["big".into()];
        }
        if *ends == wall {
            plan.caps.wall_time = Duration::from_secs(1);
        }
        plan.caps.stdout = 1000;
        let r = blindhunk_runner::execute(&plan, &ctx);
        // From the cancel; a cap that collection found, from the end of that call; otherwise from
        // the first poll, one second before the run is stopped. A cap that `df` finds also waits
        // for the 5 s that the `df` calls share.
        assert_eq!(collected.exists(), *ends == late_tar, "{tag}");
        let (took, allowed) = match *raised.lock().unwrap() {
            Some(at) => (at.elapsed(), 5),
            None if *ends == late_tar => (since(&collected), 5),
            None => (
                ending.polled.lock().unwrap().unwrap().elapsed(),
                if *ends == late_df { 11 } else { 6 },
            ),
        };
        let allowed = Duration::from_secs(allowed);
        println!("{tag}: {took:?}");
        assert!(took < allowed, "{tag}: {took:?}");
        assert_eq!(&r.termination, ends, "{tag}");
        let risks = &r.execution.residual_risks;
        let named = format!("left behind: cannot remove the container bh-{id}:");
        let told = |r: &String| r.starts_with(&named);
        assert!(risks.iter().any(told), "{tag}: {risks:?}");
        // The reason shows that the deadline, not the hung call's own end, stopped the cleanup,
        // and one deadline starts no second call.
        let cut = |r: &String| LATE.iter().any(|why| r.contains(why));
        assert!(risks.iter().any(cut), "{tag}: {risks:?}");
        let made = std::fs::read_to_string(&calls).map_or(0, |c| c.lines().count());
        // A listing that was not read whole fails before the deadline, so it is made again.
        assert!(tag == "cancel-unread" || made <= 1, "{tag}: {made} calls");
        assert!(!ending.ended.load(Ordering::SeqCst), "{tag}: the run ended");
        assert!(!labelled(&id).is_empty(), "{tag}: nothing was left");
    }
}

/// A cancel that arrives in a setup call or a `df` call, and a budget found unreadable after the
/// plan, start the same deadline: with a hung `rm` the run ends in the product's time.
#[test]
fn the_cleanup_deadline_starts_outside_the_poll_loop() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    // Only the `df` calls carry the reader's user.
    let df = "*65533:65533*";
    for (tag, hangs, then, cancelled) in [
        ("held-start", "start\\ *", "exec sleep 20", true),
        ("held-df", df, "exec sleep 20", true),
        ("unread-df", df, "echo 'df broke' >&2; exit 1", false),
    ] {
        let id = run_id(tag);
        let _cleanup = Labelled(id.clone());
        let reached = tmp.path().join(format!("{tag}-reached"));
        let slow = script(
            &dir_in(tmp.path(), &format!("bin-{tag}")).join("docker"),
            &format!(
                "case \"$*\" in {hangs}) : > '{}'; {then};; rm\\ *) exec sleep 20;; esac\nexec docker \"$@\"\n",
                reached.display()
            ),
        );
        let mut ctx = ctx_with(&dir_in(tmp.path(), tag), &id, slow);
        ctx.cancel_cleanup = Context::default().cancel_cleanup;
        ctx.docker.limit = Context::default().docker.limit;
        let raised: Arc<Mutex<Option<std::time::Instant>>> = Arc::default();
        let (at, marker) = (raised.clone(), reached.clone());
        ctx.cancel = Arc::new(move || {
            let due = cancelled && marker.exists();
            if due {
                at.lock()
                    .unwrap()
                    .get_or_insert_with(std::time::Instant::now);
            }
            due
        });
        let r = blindhunk_runner::execute(&iso("true"), &ctx);
        // From the cancel; otherwise from the failed `df`.
        let took = raised
            .lock()
            .unwrap()
            .map_or_else(|| since(&reached), |at| at.elapsed());
        println!("{tag}: {took:?}");
        assert!(took < Duration::from_secs(5), "{tag}: {took:?}");
        if cancelled {
            assert_eq!(r.termination, Termination::Cancelled, "{tag}");
        } else {
            // The leftover is told beside the ending, which stays.
            let Termination::BudgetUnobservable(why) = &r.termination else {
                panic!("{tag}: {:?}", r.termination);
            };
            assert!(why.contains("df broke"), "{tag}: {why}");
        }
        let risks = &r.execution.residual_risks;
        let named = format!("left behind: cannot remove the container bh-{id}:");
        assert!(
            risks.iter().any(|r| r.starts_with(&named)),
            "{tag}: {risks:?}"
        );
        assert!(!labelled(&id).is_empty(), "{tag}: nothing was left");
    }
}

#[test]
fn a_cleanup_time_too_large_for_the_clock_is_limited() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("huge-cleanup");
    let _cleanup = Labelled(id.clone());
    let mut ctx = ctx(tmp.path(), &id);
    ctx.cancel_cleanup = Duration::MAX;
    let mut plan = iso("sleep 90");
    plan.caps.wall_time = Duration::from_secs(1);
    let r = execute(&plan, &ctx);
    assert_eq!(r.termination, Termination::Timeout, "{}", text(&r));
    gone_or_told(&r, &id);
}

/// DEC-041: a cancel kills the `docker create` client, not the daemon's work.
#[test]
fn a_cancelled_create_that_may_still_land_is_told() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    // A failed create would read as a wrong risk note, so its message is kept.
    let failed = tmp.path().join("create-failed");
    let made = format!(
        "docker \"$@\" >/dev/null 2>'{0}.err' || cp '{0}.err' '{0}'\n",
        failed.display()
    );
    for (tag, before, told) in [("create-unseen", "", true), ("create-seen", &*made, false)] {
        let id = run_id(tag);
        let _cleanup = Labelled(id.clone());
        let started = tmp.path().join(format!("{tag}-started"));
        let hung = script(
            &dir_in(tmp.path(), &format!("bin-{tag}")).join("docker"),
            &format!(
                "case \"$1\" in create) {before}: > '{}'; exec sleep 20;; esac\nexec docker \"$@\"\n",
                started.display()
            ),
        );
        let mut ctx = ctx_with(&dir_in(tmp.path(), tag), &id, hung);
        ctx.cancel = Arc::new(move || started.exists());
        let r = execute(&iso("true"), &ctx);
        let why = std::fs::read_to_string(&failed).unwrap_or_default();
        assert!(!failed.exists(), "{tag}: `docker create` failed: {why}");
        assert_eq!(r.termination, Termination::Cancelled, "{tag}");
        let risks = &r.execution.residual_risks;
        let may = format!(
            "left behind: a failed `docker create` may still land as container bh-{id}, \
             and the next start removes it"
        );
        assert_eq!(risks.contains(&may), told, "{tag}: {risks:?}");
        assert!(labelled(&id).is_empty(), "{tag}");
    }
}

/// DEC-030: a watch that the cleanup deadline cuts short tells the container that may still
/// land, and does not end the run, so its journal entry stays.
#[test]
fn a_watch_cut_short_by_the_cleanup_deadline_keeps_the_entry() {
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("cut-short");
    let made = tmp.path().join("made");
    let fake = script(
        &dir_in(tmp.path(), "bin").join("docker"),
        &format!(
            "case \"$1\" in create) : > '{}'; exec sleep 20;; ps) ;; info) echo 8 x;; *) echo x;; esac\n",
            made.display()
        ),
    );
    let mut ctx = ctx_with(&dir_in(tmp.path(), "temp"), &id, fake);
    ctx.cancel_cleanup = Duration::ZERO;
    let ending = Arc::new(Ending::default());
    ctx.observer = Some(ending.clone());
    ctx.cancel = Arc::new(move || made.exists());
    let r = blindhunk_runner::execute(&iso("true"), &ctx);
    assert_eq!(r.termination, Termination::Cancelled);
    let may = format!(
        "left behind: a failed `docker create` may still land as container bh-{id}, \
         and the next start removes it"
    );
    let risks = &r.execution.residual_risks;
    assert!(risks.contains(&may), "{risks:?}");
    assert!(!ending.ended.load(Ordering::SeqCst), "the entry was ended");
}

/// DEC-049 item 14: a `create` that gave no id may still land when its client was killed or ended
/// with a status above 128, or the run is cancelled by the end of the watch. A plain refusal and a
/// client that never started leave nothing to come; a container that was listed has landed.
#[test]
fn a_create_whose_client_was_killed_is_told() {
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let hung = "exec sleep 20";
    let refuses = "exit 1";
    // `listed` is raised by the first `ps`, `made` by `create` itself.
    let cases = [
        // tag, create, ps, rm, cancel raised once this exists, told
        ("killed", hung, "", "", "", true),
        ("killed-cancel", hung, "", "", "listed", true),
        ("refused", refuses, "", "", "", false),
        ("refused-cancel", refuses, "", "", "listed", true),
        ("refused-cancelled", refuses, "", "", "made", true),
        ("exit-128", "exit 128", "", "", "", false),
        ("exit-129", "exit 129", "", "", "", true),
        ("sigterm", "exit 143", "", "", "", true),
        ("sigkill", "kill -9 $$", "", "", "", true),
        ("unstarted", refuses, "", "", "start", false),
        ("stuck", hung, "echo abc123", "exit 1", "", false),
        ("hung-rm", hung, "echo abc123", "exec sleep 20", "", false),
    ];
    for (tag, create, ps, rm, cancel, told) in cases {
        let id = run_id(tag);
        let listed = tmp.path().join(format!("{tag}-listed"));
        let made = tmp.path().join(format!("{tag}-made"));
        let fake = script(
            &dir_in(tmp.path(), &format!("bin-{tag}")).join("docker"),
            &format!(
                "case \"$1\" in create) : > '{}'; {create};; ps) : > '{}'; {ps};; rm) {rm};; \
                 info) echo 8 x;; *) echo x;; esac\n",
                made.display(),
                listed.display()
            ),
        );
        let mut ctx = ctx_with(&dir_in(tmp.path(), tag), &id, fake);
        ctx.docker.limit = Duration::from_secs(5);
        let ending = Arc::new(Ending {
            raise_on_start: cancel == "start",
            ..Ending::default()
        });
        ctx.observer = Some(ending.clone());
        let seen = match cancel {
            "listed" => Some(listed),
            "made" => Some(made.clone()),
            _ => None,
        };
        let asked = AtomicUsize::new(0);
        ctx.cancel = Arc::new(move || {
            // From `on_start`, the second question is the one asked before `create` starts.
            seen.as_ref().is_some_and(|marker| marker.exists())
                || ending.cancel.load(Ordering::SeqCst) && asked.fetch_add(1, Ordering::SeqCst) > 0
        });
        let r = blindhunk_runner::execute(&iso("true"), &ctx);
        let cancelled = r.termination == Termination::Cancelled;
        assert_eq!(cancelled, !cancel.is_empty(), "{tag}");
        assert_eq!(made.exists(), cancel != "start", "{tag}");
        // Also shows that `unstarted` got as far as `create`, whose client it never starts.
        let checked = r.execution.capability_check.as_ref();
        assert!(
            checked.is_some_and(|c| c.checks.iter().any(|c| c.name == "create" && !c.ok)),
            "{tag}"
        );
        let risks = &r.execution.residual_risks;
        let may = format!(
            "left behind: a failed `docker create` may still land as container bh-{id}, \
             and the next start removes it"
        );
        assert_eq!(risks.contains(&may), told, "{tag}: {risks:?}");
        if !ps.is_empty() {
            let named = format!("left behind: cannot remove the container bh-{id}:");
            let named = risks.iter().any(|r| r.starts_with(&named));
            assert!(named, "{tag}: {risks:?}");
        }
    }
}

/// DEC-049 item 13: the first artifact over a cap ends collection and starts the deadline.
#[test]
fn collection_stops_at_the_first_artifact_cap() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("first-cap");
    let _cleanup = Labelled(id.clone());
    let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
    let slow = script(
        &dir_in(tmp.path(), "bin").join("docker"),
        &format!(
            "case \"$*\" in\n\
             *' -cf - ./big') docker \"$@\"; rc=$?; : > '{}'; exit $rc;;\n\
             *' -cf - ./other') : > '{}'; exec sleep 40;;\n\
             esac\nexec docker \"$@\"\n",
            first.display(),
            second.display()
        ),
    );
    let mut ctx = ctx_with(&dir_in(tmp.path(), "temp"), &id, slow);
    ctx.cancel_cleanup = Context::default().cancel_cleanup;
    ctx.docker.limit = Context::default().docker.limit;
    let mut plan = iso("echo 0123456789 > big; echo 1 > other");
    plan.caps.artifact_bytes = 8;
    plan.artifacts = ["big", "other"].map(PathBuf::from).to_vec();
    let r = execute(&plan, &ctx);
    let took = since(&first);
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(r.termination, Termination::CapExceeded(Cap::ArtifactBytes));
    let refused: Vec<(&str, &str)> = r
        .refused_artifacts
        .iter()
        .map(|s| (s.rel.to_str().unwrap(), s.reason.as_str()))
        .collect();
    let want = [
        ("big", "artifact bytes cap exceeded"),
        ("other", "not collected: an artifact cap ended collection"),
    ];
    assert_eq!(refused, want);
    assert!(!second.exists(), "the second file was still collected");
    gone_or_told(&r, &id);
}

/// DEC-049 item 13: a client that has ended but left a process holding its pipes is still waited
/// for, and a cancel or an output cap that shows during that wait starts the deadline then.
#[test]
fn a_held_pipe_does_not_delay_the_cleanup_deadline() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    // Holds the pipes of the call for as long as the test's directory is there.
    let hold = format!(
        "while [ -d '{}' ]; do sleep 0.1; done",
        tmp.path().display()
    );
    let (cancel, stdout) = (
        Termination::Cancelled,
        Termination::CapExceeded(Cap::Stdout),
    );
    let artifact = Termination::CapExceeded(Cap::ArtifactBytes);
    for (tag, call, ends) in [
        ("piped-setup", "/bin/mkdir ", &cancel),
        ("piped-exec", "/env -i ", &cancel),
        // The holder writes past the output cap once the client has ended.
        ("piped-cap", "/env -i ", &stdout),
        ("piped-tar", " -cf - ", &artifact),
    ] {
        let id = run_id(tag);
        let _cleanup = Labelled(id.clone());
        let marker = tmp.path().join(format!("{tag}-marker"));
        let at = marker.display();
        let then = match tag {
            "piped-cap" => format!(
                "docker \"$@\"; rc=$?\n(sleep 0.3; : > '{at}'; head -c 5000 /dev/zero; {hold}) &\nexit $rc"
            ),
            // The archive is past its cap, so the client that brings it is killed: fetched
            // first, the marker is written when it is there and not before the call.
            "piped-tar" => {
                format!("docker \"$@\" > '{at}.tar'\n{hold} &\n: > '{at}'; exec cat '{at}.tar'")
            }
            _ => format!("docker \"$@\"; rc=$?\n{hold} &\n: > '{at}'; exit $rc"),
        };
        let held = script(
            &dir_in(tmp.path(), &format!("bin-{tag}")).join("docker"),
            &format!(
                "case \"$1\" in rm) exec sleep 20;; esac\n\
                 case \"$*\" in *'{call}'*) {then};; esac\nexec docker \"$@\"\n"
            ),
        );
        let mut ctx = ctx_with(&dir_in(tmp.path(), tag), &id, held);
        ctx.cancel_cleanup = Context::default().cancel_cleanup;
        ctx.docker.limit = Context::default().docker.limit;
        // True from a time late enough for the client to have been seen to end, and measured from
        // that time, however late it is first asked.
        let after = Duration::from_millis(300);
        let (seen, due) = (marker.clone(), *ends == cancel);
        ctx.cancel = Arc::new(move || due && seen.exists() && since(&seen) >= after);
        let mut plan = iso("true");
        if *ends == stdout {
            plan.caps.stdout = 1000;
        }
        if *ends == artifact {
            plan = iso("head -c 100000 /dev/zero > big");
            plan.caps.artifact_bytes = 8;
            plan.artifacts = vec!["big".into()];
        }
        let r = blindhunk_runner::execute(&plan, &ctx);
        let from = if *ends == cancel {
            after
        } else {
            Duration::ZERO
        };
        let took = since(&marker).saturating_sub(from);
        println!("{tag}: {took:?}");
        assert!(took < Duration::from_secs(5), "{tag}: {took:?}");
        assert_eq!(&r.termination, ends, "{tag}");
        let named = format!("left behind: cannot remove the container bh-{id}:");
        let risks = &r.execution.residual_risks;
        assert!(
            risks.iter().any(|r| r.starts_with(&named)),
            "{tag}: {risks:?}"
        );
    }
}

/// DEC-041: the remedy for a host with too few CPUs names what its reader can change.
#[test]
fn a_refused_cpu_rate_says_what_can_be_done() {
    let tmp = tempfile::tempdir().unwrap();
    let fake = logging_docker(
        tmp.path(),
        &tmp.path().join("log"),
        "case \"$1\" in info) exit 1;; create) echo 'range of CPUs is from 0.01 to 1.00' >&2; exit 1;; ps) ;; *) echo x;; esac\n",
    );
    let ctx = ctx_with(&dir_in(tmp.path(), "temp"), &run_id("few-cpus"), fake);
    let remedy = |plan: &Plan| refusal(&execute(plan, &ctx)).remedy.clone();
    let default = remedy(&iso("true"));
    let want = "give Docker at least 2 CPUs, or make `docker info` work, then run ";
    assert!(default.starts_with(want), "{default}");
    let mut explicit = iso("true");
    explicit.caps.cpu_rate = Some(4);
    let want = "lower the cpu_rate cap to the Docker host's CPU count or less, then run ";
    let explicit = remedy(&explicit);
    assert!(explicit.starts_with(want), "{explicit}");
}

#[test]
fn a_cancel_before_create_creates_nothing() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    for (tag, raise_on_start) in [("checked", false), ("journaled", true)] {
        let id = run_id(tag);
        let _cleanup = Labelled(id.clone());
        let checked = tmp.path().join(format!("checked-{tag}"));
        let created = tmp.path().join(format!("created-{tag}"));
        let spy = script(
            &dir_in(tmp.path(), &format!("bin-{tag}")).join("docker"),
            &format!(
                "case \"$1\" in image) : > {};; create) : > {};; esac\nexec docker \"$@\"\n",
                checked.display(),
                created.display()
            ),
        );
        let ending = Arc::new(Ending {
            raise_on_start,
            ..Ending::default()
        });
        let mut ctx = ctx_with(&dir_in(tmp.path(), tag), &id, spy);
        ctx.observer = Some(ending.clone());
        let seen = ending.clone();
        ctx.cancel = Arc::new(move || {
            seen.cancel.load(Ordering::SeqCst) || !raise_on_start && checked.exists()
        });
        let r = execute(&iso("true"), &ctx);
        assert_eq!(r.termination, Termination::Cancelled, "{tag}: {}", text(&r));
        assert!(!created.exists(), "{tag}: docker create ran");
        assert!(empty_dir(tmp.path().join(tag).as_path()));
    }
}

/// DEC-042: the Docker client's proxy settings and the container's log stay outside the sandbox.
#[test]
fn proxies_and_the_container_log_are_cut_off() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let config = dir_in(tmp.path(), "config");
    let url = "\"http://user:PROXYSENTINEL@proxy:1\"";
    let proxies = format!(
        r#"{{"proxies":{{"default":{{"httpProxy":{url},"httpsProxy":{url},"ftpProxy":{url},"noProxy":{url},"allProxy":{url}}}}}}}"#
    );
    std::fs::write(config.join("config.json"), proxies).unwrap();
    let run = |tag: &str, plan: &Plan, wrapper: &str| {
        let id = run_id(tag);
        let log = tmp.path().join(format!("{tag}.log"));
        let docker = logging_docker(&dir_in(tmp.path(), &format!("bin-{tag}")), &log, wrapper);
        let mut ctx = ctx_with(&dir_in(tmp.path(), tag), &id, docker);
        let client = ("DOCKER_CONFIG".into(), config.display().to_string());
        ctx.docker.env.push(client);
        let r = execute(plan, &ctx);
        assert!(labelled(&id).is_empty(), "{tag}");
        (r, calls(&log))
    };
    let script = "cat /proc/1/environ | tr '\\0' '\\n'; echo LOG > /proc/1/fd/1; true";
    let mut prepare = iso(script);
    prepare.kind = PlanKind::Prepare;
    prepare.mapping.deps = Some(dir_in(tmp.path(), "deps"));
    for (tag, plan) in [("cut-run", iso(script)), ("cut-prepare", prepare)] {
        let (r, seen) = run(tag, &plan, "exec docker \"$@\"\n");
        assert_eq!(r.termination, Termination::Exited(0), "{tag}: {}", text(&r));
        let out = text(&r);
        assert!(!out.contains("PROXYSENTINEL"), "{tag}: {out}");
        for name in ["HTTP", "HTTPS", "FTP", "NO", "ALL"] {
            for name in [
                format!("{name}_PROXY"),
                format!("{}_proxy", name.to_lowercase()),
            ] {
                let empty = format!("{name}=");
                assert!(out.lines().any(|l| l == empty), "{tag}: {name}: {out}");
            }
        }
        let create = seen.iter().find(|c| c[0] == "create").unwrap();
        let driver = create.windows(2).any(|w| w == ["--log-driver", "none"]);
        assert!(driver, "{tag}: {create:?}");
    }
    // A container that did not get one of the two is refused before anything runs in it.
    for (tag, flag, why) in [
        (
            "kept-proxy",
            "--env",
            "a proxy setting reached the container",
        ),
        ("kept-log", "--log-driver", "the container logs to the host"),
    ] {
        let drop_flag = format!(
            "if [ \"$1\" = create ]; then skip=; for a do shift; \
             if [ -n \"$skip\" ]; then skip=; continue; fi; \
             case \"$a\" in {flag}) skip=1; continue;; esac; set -- \"$@\" \"$a\"; done; fi\n\
             exec docker \"$@\"\n"
        );
        let (r, seen) = run(tag, &iso("true"), &drop_flag);
        let said = &refusal(&r).diagnostics[0];
        assert!(said.contains(why), "{tag}: {said}");
        assert!(seen.iter().all(|c| c[0] != "start"), "{tag}");
    }
}

/// DEC-046: output that something else still holds open is not read to its end, so it cannot pass.
#[test]
fn isolated_output_held_open_is_not_a_pass() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let id = run_id("held");
    // Only the plan's own `docker exec` leaves a process holding its pipes.
    let held = script(
        &dir_in(tmp.path(), "bin").join("docker"),
        &format!(
            "case \"$*\" in *'/env -i '*) while [ -d '{}' ]; do sleep 0.1; done & ;; esac\nexec docker \"$@\"\n",
            tmp.path().display()
        ),
    );
    let r = execute(
        &iso("echo done"),
        &ctx_with(&dir_in(tmp.path(), "temp"), &id, held),
    );
    assert!(
        matches!(&r.termination, Termination::BudgetUnobservable(why) if why.contains("not read to its end")),
        "{:?}",
        r.termination
    );
    assert!(labelled(&id).is_empty());
}

/// DEC-044: a socket this user may not use is not a Docker to install or start.
#[test]
fn a_denied_docker_socket_is_named_in_the_remedy() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("docker.sock");
    let _socket = UnixListener::bind(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root connects whatever the mode: fail there, never pass without the denial.
    let open = UnixStream::connect(&path).err().map(|e| e.kind());
    let denied = Some(io::ErrorKind::PermissionDenied);
    assert_eq!(open, denied, "run this test as an ordinary user, not root");
    let mut ctx = ctx(&dir_in(tmp.path(), "temp"), &run_id("denied"));
    // A context would override the host.
    ctx.docker
        .env
        .retain(|(k, _)| !matches!(k.as_str(), "DOCKER_HOST" | "DOCKER_CONTEXT"));
    let host = format!("unix://{}", path.display());
    ctx.docker.env.push(("DOCKER_HOST".into(), host));
    let r = execute(&iso("true"), &ctx);
    let want = format!(
        "your user may not use the Docker socket; join the `docker` group (root-equivalent), then run {REMEDY}"
    );
    assert_eq!(refusal(&r).remedy, want, "{}", text(&r));
}

/// DEC-046: a process in the container cannot leave a core dump on the host.
#[test]
fn a_container_process_cannot_dump_core() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let tmp = tempfile::tempdir().unwrap();
    // Run through `docker exec`, as the plan is: the limit must hold there too.
    let ctx = ctx(tmp.path(), &run_id("core"));
    let r = execute(&iso("grep 'core file' /proc/self/limits"), &ctx);
    let line: Vec<&str> = std::str::from_utf8(&r.stdout)
        .unwrap()
        .split_whitespace()
        .collect();
    assert_eq!(line, ["Max", "core", "file", "size", "1", "1", "bytes"]);
}
