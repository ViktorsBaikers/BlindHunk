#![cfg(target_os = "linux")]
//! Write-ahead journal and recovery. Journals are written by the real observer or crafted by hand;
//! every one lives in a temp directory, and only processes and containers made here are targets.

mod support;

use blindhunk_runner::journal::{Journal, RecoverReport, recover};
use blindhunk_runner::local::procfs::read_stat;
use blindhunk_runner::oci::images::BUSYBOX;
use blindhunk_runner::outcome::{Cap, RunObserver, Start, Termination};
use blindhunk_runner::plan::{Context, Input, Plan, Tier};
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use support::{
    LATE, Labelled, docker, docker_gate, execute, remove_container, script, sh, tolerated, watchdog,
};

fn temp() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    (tmp, dir)
}

/// The journal directory as the writer makes it, whatever the umask; recovery removes it when
/// it empties it.
fn private(dir: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .unwrap();
}

fn dir_in(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn ctx(temp_root: &Path) -> Context {
    let mut docker = Context::default().docker;
    // No time is measured: a stalled daemon gets longer than the 30 s default.
    docker.limit = Duration::from_secs(300);
    Context {
        docker,
        temp_root: temp_root.to_path_buf(),
        // Real removals can be slow on a busy host; the 4 s default has its own tests.
        cancel_cleanup: Duration::from_secs(60),
        ..Context::default()
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A process of this test, in its own process group, killed and reaped on drop.
struct Sleeper(Child);

impl Sleeper {
    fn new() -> Self {
        let child = Command::new("sleep").arg("120").process_group(0).spawn();
        Self(child.unwrap())
    }

    /// (pid, start time, process group)
    fn id(&self) -> (u32, u64, u32) {
        identity(self.0.id())
    }

    fn alive(&self) -> bool {
        read_stat(Path::new("/proc"), self.0.id()).is_some_and(|s| s.state != 'Z')
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn identity(pid: u32) -> (u32, u64, u32) {
    let stat = read_stat(Path::new("/proc"), pid).unwrap();
    (pid, stat.starttime, stat.pgid)
}

/// An owner that is gone: this process's pid with another start time.
fn dead() -> (u32, u64) {
    let (pid, start, _) = identity(std::process::id());
    (pid, start + 1)
}

fn boot() -> String {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    id.trim().to_owned()
}

fn pid_ns() -> u64 {
    fs::metadata("/proc/self/ns/pid").unwrap().ino()
}

fn root((pid, starttime, pgid): (u32, u64, u32)) -> Value {
    json!({"v": 1, "type": "root", "pid": pid, "starttime": starttime, "pgid": pgid})
}

struct Entry {
    id: String,
    tier: &'static str,
    owner: (u32, u64),
    temp_root: PathBuf,
    scratch: PathBuf,
    at: u64,
    boot: String,
    pid_ns: u64,
}

impl Entry {
    fn new(id: &str, temp_root: &Path) -> Self {
        Self {
            id: id.into(),
            tier: "trusted-local",
            owner: dead(),
            temp_root: temp_root.to_path_buf(),
            scratch: temp_root.join(format!("bh-work-{id}")),
            at: now(),
            boot: boot(),
            pid_ns: pid_ns(),
        }
    }

    fn lines(&self, records: &[Value]) -> String {
        let docker = self.tier == "isolated";
        let start = json!({"v": 1, "type": "start", "run_id": self.id,
            "owner": {"pid": self.owner.0, "starttime": self.owner.1}, "tier": self.tier,
            "temp_root": self.temp_root, "scratch": self.scratch,
            "boot": self.boot, "pid_ns": self.pid_ns,
            "container": docker.then(|| format!("bh-{}", self.id)),
            "label": docker.then(|| format!("blindhunk.run={}", self.id)), "at": self.at});
        std::iter::once(&start)
            .chain(records)
            .map(|r| format!("{r}\n"))
            .collect()
    }

    fn write(&self, dir: &Path, records: &[Value]) -> PathBuf {
        private(dir);
        let path = dir.join(format!("{}.jsonl", self.id));
        fs::write(&path, self.lines(records)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }
}

fn count(report: &RecoverReport) -> u32 {
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    report.recovered
}

#[test]
fn recovery_spares_reused_pid() {
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let (stranger, other) = (Sleeper::new(), Sleeper::new());
    let (pid, start, pgid) = stranger.id();
    let entry = Entry::new("run-reused", &tmp);
    let (live_pid, live_start, live_pgid) = other.id();
    let path = entry.write(
        &journal,
        &[
            root((pid, start + 1, pgid)),
            root((live_pid, live_start, live_pgid + 1)),
        ],
    );
    assert!(stranger.alive() && other.alive());
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 0);
    assert!(stranger.alive(), "another start time was signalled");
    assert!(other.alive(), "another process group was signalled");
    assert!(!path.exists());

    // The owner is alive: its run is not touched, whatever its journal names.
    let (me, my_start, _) = identity(std::process::id());
    let mut entry = Entry::new("run-live", &tmp);
    entry.owner = (me, my_start);
    let path = entry.write(&journal, &[root(stranger.id())]);
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 0);
    assert!(stranger.alive() && path.exists());
    fs::remove_file(&path).unwrap();

    // Another process holds the journal: the run is its business.
    let entry = Entry::new("run-held", &tmp);
    let path = entry.write(&journal, &[root(stranger.id())]);
    let held = fs::File::open(&path).unwrap();
    held.lock().unwrap();
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 0);
    assert!(stranger.alive() && path.exists());
    // Unlocked, not only closed: a child another test just forked may still share the descriptor.
    held.unlock().unwrap();

    // The same journal, free and matching, does kill: the cases above are not vacuous.
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 1);
    assert!(!stranger.alive() && !path.exists());
    assert!(other.alive());
}

/// Removes the containers this test made, by id.
struct Containers(Vec<String>);

impl Drop for Containers {
    fn drop(&mut self) {
        for id in &self.0 {
            remove_container(id);
        }
    }
}

impl Containers {
    fn run(&mut self, extra: &[&str]) -> String {
        let mut args = vec!["run", "-d", "--pull", "never", "--network", "none"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&[BUSYBOX.reference, "sleep", "120"]);
        let id = docker(&args);
        assert!(!id.is_empty(), "docker run failed");
        self.0.push(id.clone());
        id
    }
}

fn running(id: &str) -> bool {
    let out = Command::new("docker")
        .args(["inspect", "--format", "{{.State.Running}}", id])
        .output()
        .unwrap();
    let gone = String::from_utf8_lossy(&out.stderr)
        .to_lowercase()
        .contains("no such");
    assert!(out.status.success() || gone, "docker inspect {id}: {out:?}");
    out.stdout.starts_with(b"true")
}

#[test]
fn recovery_skips_unlabelled_container() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let run = format!("t{}-unlabelled", std::process::id());
    let mut made = Containers(Vec::new());
    // Carries the journaled name and no label; then another run's label.
    let unlabelled = made.run(&["--name", &format!("bh-{run}")]);
    let other = made.run(&["--label", &format!("blindhunk.run={run}x")]);
    let labelled = made.run(&["--label", &format!("blindhunk.run={run}")]);
    let mut entry = Entry::new(&run, &tmp);
    entry.tier = "isolated";
    let path = entry.write(
        &journal,
        &[json!({"v": 1, "type": "container", "id": unlabelled})],
    );
    assert!([&unlabelled, &other, &labelled].iter().all(|c| running(c)));
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 1);
    assert!(running(&unlabelled), "an unlabelled container was touched");
    assert!(running(&other), "another run's container was touched");
    assert_eq!(
        docker(&[
            "ps",
            "-aq",
            "--no-trunc",
            "--filter",
            &format!("id={labelled}")
        ]),
        ""
    );
    assert!(!path.exists());
}

/// The journal under test with a look at each step.
struct Watched {
    journal: Journal,
    file: PathBuf,
    marker: PathBuf,
    seen: Mutex<Vec<String>>,
}

impl Watched {
    fn new(dir: &Path, id: &str, marker: PathBuf) -> Self {
        Self {
            journal: Journal::new(dir.to_path_buf()),
            file: dir.join(format!("{id}.jsonl")),
            marker,
            seen: Mutex::default(),
        }
    }

    fn text(&self) -> String {
        fs::read_to_string(&self.file).unwrap_or_default()
    }
}

impl RunObserver for Watched {
    fn on_start(&self, start: &Start) -> io::Result<()> {
        assert!(!self.file.exists());
        self.journal.on_start(start)?;
        self.seen.lock().unwrap().push(self.text());
        Ok(())
    }
    fn on_root(&self, pid: u32, starttime: u64, pgid: u32) -> io::Result<()> {
        self.journal.on_root(pid, starttime, pgid)?;
        // The child is blocked until this returns: give one that is not a chance to show it.
        std::thread::sleep(Duration::from_millis(300));
        assert!(!self.marker.exists(), "the child ran before the release");
        self.seen.lock().unwrap().push(self.text());
        Ok(())
    }
    fn on_proc(&self, pid: u32, starttime: u64, pgid: u32) {
        self.journal.on_proc(pid, starttime, pgid);
        fs::write(self.marker.with_extension("proc"), "").unwrap();
    }
    fn on_container(&self, id: &str) {
        self.journal.on_container(id);
    }
    fn on_poll(&self, tick: u64) {
        self.journal.on_poll(tick);
    }
    fn on_end(&self) {
        let mode = |p: &Path| fs::metadata(p).map_or(0, |m| m.mode() & 0o777);
        assert_eq!(mode(&self.file), 0o600);
        assert_eq!(mode(self.file.parent().unwrap()), 0o700);
        let all: String = fs::read_dir(self.file.parent().unwrap())
            .unwrap()
            .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
            .collect();
        self.seen.lock().unwrap().push(all);
        self.journal.on_end();
    }
}

fn watched_run(plan: &Plan, tmp: &Path) -> (Arc<Watched>, blindhunk_runner::outcome::RunResult) {
    let journal = tmp.join("data/journal");
    let spy = Arc::new(Watched::new(&journal, "run-watched", tmp.join("marker")));
    let mut context = ctx(tmp);
    context.run_id = "run-watched".into();
    context.observer = Some(spy.clone());
    let result = execute(plan, &context);
    (spy, result)
}

fn records(text: &str) -> Vec<Value> {
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Proves the order of the writes, not that fsync made them durable.
#[test]
fn journal_written_before_release() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let plan = sh(&format!(": > {}", tmp.join("marker").display()));
    let (spy, result) = watched_run(&plan, &tmp);
    assert_eq!(result.termination, Termination::Exited(0));
    assert!(tmp.join("marker").exists());
    let seen = spy.seen.lock().unwrap();
    let start = records(&seen[0]);
    assert_eq!(start.len(), 1);
    assert_eq!(
        (&start[0]["v"], &start[0]["type"]),
        (&json!(1), &json!("start"))
    );
    assert_eq!(start[0]["owner"]["pid"], std::process::id());
    assert_eq!(start[0]["temp_root"], json!(tmp));
    // The machine is named by a hash, never by the id itself.
    let id = fs::read_to_string("/etc/machine-id").unwrap();
    let machine = start[0]["machine"].as_str().unwrap_or_default();
    assert_eq!(machine.len(), 16, "{}", start[0]);
    assert!(!id.contains(machine) && !seen[0].contains(id.trim()));
    let rooted = records(&seen[1]);
    assert_eq!(rooted.len(), 2);
    assert_eq!(rooted[1]["type"], "root");
    assert!(rooted[1]["starttime"].as_u64().unwrap() > 0);
    assert_eq!(rooted[1]["pid"], rooted[1]["pgid"]);
    assert!(!spy.file.exists(), "a clean run leaves no entry");

    // A journal that cannot be written stops the run before anything runs.
    for dir in ["", "relative"] {
        let mut context = ctx(&tmp);
        context.observer = Some(Arc::new(Journal::new(dir.into())));
        let result = execute(&sh(": > ran"), &context);
        assert!(
            matches!(&result.termination, Termination::Error(e) if e.contains("journal")),
            "{:?}",
            result.termination
        );
    }
    assert!(!Path::new("relative").exists());
}

#[test]
fn journal_holds_no_argv_or_env_values() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let source = tmp.join("source");
    fs::write(&source, "INPUTSENTINEL").unwrap();
    // Up until a child of the run has been journaled.
    let mut plan = sh(&format!(
        "until [ -e {} ]; do sleep 0.05; done; echo ARGVSENTINEL $SECRETNAME; cat in >&2",
        tmp.join("marker.proc").display()
    ));
    plan.env.push(("SECRETNAME".into(), "VALUESENTINEL".into()));
    plan.inputs = vec![Input {
        rel: "in".into(),
        root: tmp.clone(),
        source,
    }];
    let (spy, result) = watched_run(&plan, &tmp);
    assert_eq!(result.termination, Termination::Exited(0));
    let text = spy.seen.lock().unwrap().last().unwrap().clone();
    for secret in ["SENTINEL", "SECRETNAME", "echo", "/bin/sh", "PATH", "LANG"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    let records = records(&text);
    let kinds: Vec<&str> = records
        .iter()
        .map(|r| r["type"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"proc"), "{kinds:?}");
    let allowed = [
        "v",
        "type",
        "run_id",
        "owner",
        "tier",
        "temp_root",
        "scratch",
        "container",
        "label",
        "at",
        "boot",
        "pid_ns",
        "machine",
        "daemon",
        "pid",
        "starttime",
        "pgid",
        "id",
    ];
    for record in &records {
        for key in record.as_object().unwrap().keys() {
            assert!(allowed.contains(&key.as_str()), "{key} in {record}");
        }
    }
}

/// Rewrites the start record of the journal at `path`.
fn amend(path: &Path, change: impl FnOnce(&mut Value)) {
    let text = fs::read_to_string(path).unwrap();
    let (first, rest) = text.split_once('\n').unwrap();
    let mut start: Value = serde_json::from_str(first).unwrap();
    change(&mut start);
    fs::write(path, format!("{start}\n{rest}")).unwrap();
}

#[test]
fn failed_create_entry_outlives_an_empty_sweep_and_removes_a_late_container() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = tmp.join("data/journal");
    let run = format!("t{}-failed-create", std::process::id());
    let mut plan = sh("true");
    plan.tier = Tier::Isolated;
    plan.mapping.image = Some(blindhunk_runner::plan::ImageRef(BUSYBOX.reference.into()));
    let mut context = ctx(&tmp);
    context.run_id = run.clone();
    context.observer = Some(Arc::new(Journal::new(journal.clone())));
    context.docker.program = script(
        &tmp.join("docker"),
        "case \"$1\" in create) exit 1;; esac\nexec docker \"$@\"",
    );
    let result = execute(&plan, &context);
    assert!(
        matches!(result.termination, Termination::Refused(_)),
        "{:?}",
        result.termination
    );
    drop(context);
    let path = journal.join(format!("{run}.jsonl"));
    assert!(
        path.exists(),
        "a failed create may still land: {:?}",
        result.termination
    );
    let (pid, start) = dead();
    amend(&path, |r| {
        r["owner"] = json!({"pid": pid, "starttime": start})
    });

    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 0);
    assert!(path.exists(), "an empty sweep dropped the entry");
    let mut made = Containers(Vec::new());
    let late = made.run(&["--label", &format!("blindhunk.run={run}")]);
    assert!(running(&late));
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 1);
    assert_eq!(
        docker(&["ps", "-aq", "--filter", &format!("id={late}")]),
        ""
    );

    // A clock stepped back a little keeps the entry; past the grace period either way drops it.
    assert!(path.exists());
    amend(&path, |r| r["at"] = json!(now() + 60));
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 0);
    assert!(path.exists());
    amend(&path, |r| r["at"] = json!(now() - 590));
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 0);
    assert!(path.exists(), "dropped inside the grace period");
    let kept = fs::read_to_string(&path).unwrap();
    for at in [now() - 601, now() + 3600] {
        private(&journal);
        fs::write(&path, &kept).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        amend(&path, |r| r["at"] = json!(at));
        assert_eq!(count(&recover(&journal, &ctx(&tmp))), 0);
        assert!(!path.exists(), "{at}");
    }
}

/// DEC-030: a warning about an entry that could not be dealt with names what may remain.
#[test]
fn recovery_warnings_name_what_may_remain() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    // Not to be opened, twice, and not to be read.
    dir_in(&journal, "run-dir.jsonl");
    let closed = Entry::new("run-closed", &tmp).write(&journal, &[]);
    mode(&closed, 0o000);
    let entry = Entry::new("run-v2", &tmp);
    let path = entry.write(&journal, &[]);
    fs::write(&path, entry.lines(&[]).replace("\"v\":1", "\"v\":2")).unwrap();
    let shared = Entry::new("run-shared", &tmp).write(&journal, &[]);
    mode(&shared, 0o666);
    let report = recover(&journal, &ctx(&tmp));
    let warnings = &report.warnings;
    assert_eq!(warnings.len(), 4, "{warnings:?}");
    for (id, why) in [
        ("run-dir", "cannot open it"),
        ("run-closed", "cannot open it"),
        ("run-v2", "unknown journal version"),
        ("run-shared", "not a private file"),
    ] {
        let held = format!(
            "it may still hold a container bh-{id}, a bh-work- scratch directory and processes in another pid namespace"
        );
        let named = format!("{id}.jsonl");
        let said = warnings.iter().find(|w| w.contains(&named)).unwrap();
        assert!(said.contains(why) && said.contains(&held), "{said}");
    }

    // Finished, or cut off before anything ran, but not to be deleted.
    fs::remove_dir(journal.join("run-dir.jsonl")).unwrap();
    for path in [closed, path, shared] {
        fs::remove_file(path).unwrap();
    }
    Entry::new("run-done", &tmp).write(&journal, &[]);
    let cut = journal.join("run-cut.jsonl");
    fs::write(&cut, "{\"v\":1").unwrap();
    mode(&cut, 0o600);
    let file = fs::File::options().write(true).open(&cut).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(601))
        .unwrap();
    mode(&journal, 0o500);
    let report = recover(&journal, &ctx(&tmp));
    let warnings = &report.warnings;
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings.iter().all(|w| w.contains("cannot delete it")),
        "{warnings:?}"
    );

    // A directory that another user can write is to be fixed, and never deleted.
    mode(&journal, 0o777);
    let report = recover(&journal, &ctx(&tmp));
    let said = &report.warnings[0];
    assert!(
        said.ends_with(
            "fix the owner or mode of that directory, or move aside what is not a directory, and never delete it"
        ),
        "{said}"
    );
    mode(&journal, 0o700);
}

#[test]
fn recovery_treats_journal_files_as_untrusted() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let victim = Sleeper::new();
    let kill = [root(victim.id())];
    let mut kept = Vec::new();

    // Unknown version, another run's id, group-writable, and a symlink to a fine journal.
    let entry = Entry::new("run-v2", &tmp);
    let path = entry.write(&journal, &kill);
    fs::write(&path, entry.lines(&kill).replace("\"v\":1", "\"v\":2")).unwrap();
    kept.push(path);
    let path = Entry::new("run-other", &tmp).write(&journal, &kill);
    fs::rename(&path, journal.join("run-renamed.jsonl")).unwrap();
    let renamed = format!("its scratch is {:?}", tmp.join("bh-work-run-other"));
    kept.push(journal.join("run-renamed.jsonl"));
    let path = Entry::new("run-shared", &tmp).write(&journal, &kill);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o620)).unwrap();
    kept.push(path);
    let outside = Entry::new("run-link", &tmp).write(&dir_in(&tmp, "outside"), &kill);
    symlink(&outside, journal.join("run-link.jsonl")).unwrap();
    kept.push(journal.join("run-link.jsonl"));

    // Scratch paths that are not this run's: a symlink, a nested one, another name.
    let precious = dir_in(&tmp, "precious");
    fs::write(precious.join("keep"), "x").unwrap();
    let mut entry = Entry::new("run-scratch-link", &tmp);
    symlink(&precious, &entry.scratch).unwrap();
    kept.push(entry.write(&journal, &[]));
    let nested = dir_in(&precious, "bh-work-nested");
    entry = Entry::new("run-nested", &tmp);
    entry.scratch = nested.clone();
    kept.push(entry.write(&journal, &[]));
    entry = Entry::new("run-named", &tmp);
    entry.scratch = precious.clone();
    kept.push(entry.write(&journal, &[]));
    // A trailing `/.` would follow the link.
    let link = tmp.join("bh-work-dotted");
    symlink(&precious, &link).unwrap();
    entry = Entry::new("run-dotted", &tmp);
    entry.scratch = PathBuf::from(format!("{}/.", link.display()));
    kept.push(entry.write(&journal, &[]));

    assert!(victim.alive());
    let report = recover(&journal, &ctx(&tmp));
    assert_eq!(report.recovered, 0);
    assert_eq!(report.warnings.len(), kept.len(), "{:?}", report.warnings);
    let said = report
        .warnings
        .iter()
        .find(|w| w.contains("names another run"));
    assert!(said.is_some_and(|w| w.contains(&renamed)), "{report:?}");
    assert!(victim.alive());
    assert!(kept.iter().all(|p| p.symlink_metadata().is_ok()));
    assert!(precious.join("keep").exists() && nested.exists());
    for path in kept {
        fs::remove_file(path).unwrap();
    }

    // A record cut off by the crash is not acted on; the scratch of the run still goes.
    let entry = Entry::new("run-cut", &tmp);
    fs::create_dir(&entry.scratch).unwrap();
    symlink(&precious, entry.scratch.join("out")).unwrap();
    let path = entry.write(&journal, &[]);
    let cut = root(victim.id()).to_string();
    fs::write(&path, entry.lines(&[]) + &cut).unwrap();
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 1);
    assert!(victim.alive() && !entry.scratch.exists() && !path.exists());
    assert!(precious.join("keep").exists());

    // Without Docker the entry and its scratch wait for the next start.
    let mut entry = Entry::new("run-nodocker", &tmp);
    entry.tier = "isolated";
    fs::create_dir(&entry.scratch).unwrap();
    let path = entry.write(&journal, &[]);
    let mut context = ctx(&tmp);
    context.docker.program = "/nonexistent/docker".into();
    let report = recover(&journal, &context);
    assert_eq!((report.recovered, report.warnings.len()), (0, 1));
    assert!(path.exists() && entry.scratch.exists());
    fs::remove_file(&path).unwrap();

    // A whole line that is no start record may name anything: it stays, however old.
    private(&journal);
    let path = journal.join("run-garbled.jsonl");
    fs::write(&path, "{\"v\":1,\"type\":\"start\"}\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(601))
        .unwrap();
    let report = recover(&journal, &ctx(&tmp));
    assert!(path.exists());
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    let advice = "clean up what it names only when no run is using it, and delete the file";
    let held = "it may still hold a container bh-run-garbled";
    let said = &report.warnings[0];
    assert!(said.contains(advice) && said.contains(held), "{report:?}");

    // So does one too large to read.
    file.set_len((16 << 20) + 1).unwrap();
    let report = recover(&journal, &ctx(&tmp));
    assert!(path.exists());
    let said = &report.warnings[0];
    assert!(
        said.contains("too large") && said.contains(held),
        "{report:?}"
    );
    fs::remove_file(&path).unwrap();

    // A file cut before its first record ran nothing; it goes once it is old.
    private(&journal);
    let path = journal.join("run-empty.jsonl");
    fs::write(&path, "{\"v\":1").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 0);
    assert!(path.exists());
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(601))
        .unwrap();
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 0);
    assert!(!path.exists());
}

/// A new user and mount namespace with `name` alone run inside it, so its mounts are private and
/// go with the process. False in the outer process, after the inner one passed (or the host has
/// no unprivileged namespaces).
fn in_namespace(name: &str, says: &str) -> bool {
    const CASE: &str = "BH_NAMESPACE_CASE";
    if let Ok(kernel) = std::env::var(CASE) {
        if kernel == "no-openat2" {
            refuse(libc::SYS_openat2, libc::ENOSYS);
        }
        return true;
    }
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
        io::Write::write_all(
            &mut io::stderr(),
            b"NOT-RUN: no unprivileged user and mount namespace\n",
        )
        .unwrap();
        return false;
    }
    let exe = std::env::current_exe().unwrap();
    for kernel in ["openat2", "no-openat2"] {
        let mut command = Command::new("unshare");
        command.args(["-Umr", "--propagation", "private"]);
        command.arg(&exe).args([name, "--exact", "--nocapture"]);
        let out = command.env(CASE, kernel).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && said.contains("1 passed") && said.contains(says),
            "{kernel}: {said}"
        );
        // The child's output is kept here, so its own lines of this kind are passed on.
        for line in said.lines() {
            if line.starts_with("TOLERATED: ") || line.starts_with("NOT-RUN: ") {
                let line = format!("{line}\n");
                io::Write::write_all(&mut io::stderr(), line.as_bytes()).unwrap();
            }
        }
    }
    false
}

/// Makes this thread, and what it spawns, see a system call fail: a sandbox or an older kernel.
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

fn bind(source: &Path, target: &Path) {
    let status = Command::new("mount")
        .arg("--bind")
        .args([source, target])
        .status()
        .unwrap();
    assert!(status.success());
}

fn unmount(target: &Path) {
    let status = Command::new("umount").arg(target).status().unwrap();
    assert!(status.success());
}

/// Mounts `victim` at `work/a mnt` of the run's scratch once it is journaled.
struct Mounting {
    journal: Journal,
    victim: PathBuf,
    mounted: Mutex<Option<PathBuf>>,
    polled: Arc<AtomicBool>,
}

impl RunObserver for Mounting {
    fn on_start(&self, start: &Start) -> io::Result<()> {
        self.journal.on_start(start)?;
        let target = start.scratch.join("work/a mnt");
        fs::create_dir_all(&target).unwrap();
        bind(&self.victim, &target);
        *self.mounted.lock().unwrap() = Some(target);
        Ok(())
    }
    fn on_container(&self, id: &str) {
        self.journal.on_container(id);
    }
    fn on_poll(&self, _: u64) {
        self.polled.store(true, Ordering::SeqCst);
    }
    fn on_end(&self) {
        self.journal.on_end();
    }
}

#[test]
fn a_mount_under_the_scratch_stops_removal_in_a_run_and_in_recovery() {
    let name = "a_mount_under_the_scratch_stops_removal_in_a_run_and_in_recovery";
    // The leftover of a run that keeps its own ending is told on stderr.
    if !in_namespace(name, "warning: left behind") {
        return;
    }
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let victim = dir_in(&tmp, "victim");
    fs::write(victim.join("keep"), "x").unwrap();
    let journal = tmp.join("data/journal");
    // How each run ends, and so whether its leftover is the ending or is reported beside it.
    let mut wall = sh("sleep 30");
    wall.caps.wall_time = Duration::from_secs(1);
    let mut loud = sh("yes");
    loud.caps.stdout = 1000;
    let ways = [
        (sh("true"), None),
        (wall, Some(Termination::Timeout)),
        (sh("sleep 90"), Some(Termination::Cancelled)),
        (loud, Some(Termination::CapExceeded(Cap::Stdout))),
    ];
    let mut plans: Vec<_> = ways.iter().map(|w| (w.clone(), false)).collect();
    if docker_gate() {
        let isolated = |(mut plan, kept): (Plan, Option<Termination>)| {
            plan.tier = Tier::Isolated;
            plan.mapping.image = Some(blindhunk_runner::plan::ImageRef(BUSYBOX.reference.into()));
            (plan, kept)
        };
        plans.extend(ways.iter().map(|w| (isolated(w.clone()), false)));
        // The cut runs again, their container stuck too: two leftovers.
        plans.extend(ways[1..].iter().map(|w| (isolated(w.clone()), true)));
    }
    let stuck_docker = script(
        &tmp.join("docker"),
        "case \"$1\" in rm) exit 1;; esac\nexec docker \"$@\"",
    );
    for (number, ((plan, kept), stuck)) in plans.iter().enumerate() {
        let run = format!("t{}-mounted-{number}", std::process::id());
        let labelled = Labelled(run.clone());
        let observer = Arc::new(Mounting {
            journal: Journal::new(journal.clone()),
            victim: victim.clone(),
            mounted: Mutex::default(),
            polled: Arc::default(),
        });
        let mut context = ctx(&tmp);
        context.run_id = run.clone();
        context.observer = Some(observer.clone());
        if *stuck {
            context.docker.program = stuck_docker.clone();
        }
        if *kept == Some(Termination::Cancelled) {
            let polled = observer.polled.clone();
            context.cancel = Arc::new(move || polled.load(Ordering::SeqCst));
        }
        let result = execute(plan, &context);
        assert!(victim.join("keep").exists(), "removal crossed the mount");
        match kept {
            None => assert!(
                matches!(&result.termination, Termination::Error(e) if e.contains("mount")),
                "{:?}",
                result.termination
            ),
            Some(kept) => assert_eq!(&result.termination, kept, "run {number}"),
        }
        // Told whatever the ending, so a later cancel cannot hide it.
        let risks = &result.execution.residual_risks;
        let told = |what: &str| {
            risks
                .iter()
                .any(|r| r.starts_with("left behind: ") && r.contains(what))
        };
        assert!(told("a mount at"), "run {number}: {risks:?}");
        // Under load the listings and the removal can overrun their shared deadline.
        let overran = risks.iter().any(|r| {
            r.starts_with("left behind: ")
                && r.contains("container")
                && LATE.iter().any(|why| r.contains(why))
        });
        assert!(
            told("container") == *stuck || (!*stuck && overran),
            "run {number}: {risks:?}"
        );
        let name = format!("container bh-{run}:");
        assert!(!told("container") || told(&name), "run {number}: {risks:?}");
        let path = journal.join(format!("{run}.jsonl"));
        assert!(path.exists(), "the entry of a leftover is gone");
        let target = observer.mounted.lock().unwrap().clone().unwrap();
        let scratch = target.parent().unwrap().parent().unwrap().to_path_buf();
        fs::write(scratch.join("work/own"), "y").unwrap();
        drop((context, observer));
        let (pid, start) = dead();
        amend(&path, |r| {
            r["owner"] = json!({"pid": pid, "starttime": start})
        });

        // Recovery's own `rm` calls are seen: a run is counted when this start removed it.
        let removing = tmp.join(format!("removing-{number}"));
        let mut recovering = ctx(&tmp);
        recovering.docker.program = script(
            &tmp.join(format!("recovering-{number}")),
            &format!(
                "[ \"$1\" = rm ] && : > '{}'\nexec docker \"$@\"",
                removing.display()
            ),
        );
        let report = recover(&journal, &recovering);
        assert!(victim.join("keep").exists(), "recovery crossed the mount");
        assert!(scratch.join("work/own").exists(), "something was removed");
        assert!(path.exists(), "run {number}: {report:?}");
        // Under load the daemon may still be at the run's own `rm`: recovery then has to name the
        // container it left, and the next start removes it.
        let named = report
            .warnings
            .iter()
            .any(|w| w.contains("cannot remove its containers"));
        if named {
            tolerated(&format!(
                "recovery of {run} (run {number}) left its containers to the next start and said so: {:?}",
                report.warnings
            ));
        }
        if plan.tier == Tier::Isolated && !named {
            assert_eq!(
                labelled.ids(),
                Vec::<String>::new(),
                "run {number}: {report:?}"
            );
        }
        // The run counts at the first start that removes something of it, and never again.
        let first = u32::from(!named && removing.exists());
        let counts = (report.recovered, report.warnings.len());
        assert_eq!(counts, (first, 1), "run {number}: {report:?}");
        assert!(
            named || report.warnings[0].contains("mount"),
            "{:?}",
            report.warnings
        );

        unmount(&target);
        // The daemon may still be at an `rm` whose client a deadline cut off, also while the
        // container still shows as running. An `rm` without `-f` leaves a running container as
        // it is and says whether a removal of it is under way.
        // Only those are probed: `rm` would remove a created or exited leftover itself.
        let under_way = |id: &String| {
            let ask = ["inspect", "--format", "{{.State.Status}}", id];
            let state = Command::new("docker").args(ask).output().unwrap();
            let state = String::from_utf8_lossy(&state.stdout);
            if !matches!(state.trim(), "running" | "removing") {
                return false;
            }
            let out = Command::new("docker").args(["rm", id]).output().unwrap();
            String::from_utf8_lossy(&out.stderr).contains("already in progress")
        };
        while plan.tier == Tier::Isolated && labelled.ids().iter().any(under_way) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let report = recover(&journal, &ctx(&tmp));
        assert_eq!(count(&report), 1 - first, "run {number}");
        assert!(!scratch.exists() && victim.join("keep").exists());
        if plan.tier == Tier::Isolated {
            assert_eq!(labelled.ids(), Vec::<String>::new(), "run {number}");
        }
    }
}

#[test]
fn a_kept_entry_is_marked_so_its_run_is_counted_once() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    // The staging directory is not the CLI's, so the entry stays whatever else goes.
    let plain = dir_in(&tmp, "plain");
    let entry = Entry::new("run-partial", &tmp);
    let kept = |journal: &Path| {
        let path = entry.write(journal, &[]);
        amend(&path, |r| r["staging"] = json!(plain));
        path
    };
    let start = |journal: &Path, counted: u32| {
        fs::create_dir(&entry.scratch).unwrap();
        let report = recover(journal, &ctx(&tmp));
        let seen = (report.recovered, report.warnings.len());
        assert_eq!(seen, (counted, 1), "{:?}", report.warnings);
    };
    let journal = dir_in(&tmp, "journal");
    let path = kept(&journal);
    // The crash cut the last line off.
    let cut = fs::read_to_string(&path).unwrap() + "{\"v\":1,\"type\":\"pro";
    fs::write(&path, &cut).unwrap();
    let marked = format!("{cut}\n{{\"v\":1,\"type\":\"recovered\"}}\n");
    for counted in [1, 0] {
        start(&journal, counted);
        assert!(!entry.scratch.exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), marked);
    }
    // A mark that cannot be written: the run is counted all the same.
    let journal = dir_in(&tmp, "read-only");
    let path = kept(&journal);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    let before = fs::read_to_string(&path).unwrap();
    for _ in 0..2 {
        start(&journal, 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }
    // Nothing is appended through a symlink.
    let target = kept(&dir_in(&tmp, "elsewhere"));
    let journal = dir_in(&tmp, "linked");
    symlink(&target, journal.join("run-partial.jsonl")).unwrap();
    let before = fs::read_to_string(&target).unwrap();
    start(&journal, 0);
    assert!(entry.scratch.exists());
    assert_eq!(fs::read_to_string(&target).unwrap(), before);
}

#[test]
fn marking_an_entry_removed_meanwhile_does_not_recreate_it() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let mut entry = Entry::new("run-vanished", &tmp);
    entry.tier = "isolated";
    // No container record, so the entry is waited for, and marked.
    let path = entry.write(&journal, &[]);
    // A Docker that lists one container, and removes the entry along with it.
    let mut context = ctx(&tmp);
    context.docker.program = script(
        &tmp.join("docker"),
        &format!(
            "case \"$1\" in ps) [ -e {gone} ] || echo abc123;; rm) : > {gone}; rm {path};; esac",
            gone = tmp.join("gone").display(),
            path = path.display()
        ),
    );
    assert_eq!(count(&recover(&journal, &context)), 1);
    assert!(tmp.join("gone").exists() && !path.exists());
}

#[test]
fn an_entry_on_a_read_only_filesystem_is_still_recovered() {
    let name = "an_entry_on_a_read_only_filesystem_is_still_recovered";
    if !in_namespace(name, "") {
        return;
    }
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let mount = |args: &[&str]| {
        let status = Command::new("mount").args(args).arg(&journal).status();
        assert!(status.unwrap().success(), "{args:?}");
    };
    mount(&["-t", "tmpfs", "-o", "mode=0700", "none"]);
    let entry = Entry::new("run-read-only", &tmp);
    fs::create_dir(&entry.scratch).unwrap();
    let path = entry.write(&journal, &[]);
    mount(&["-o", "remount,bind,ro"]);
    let report = recover(&journal, &ctx(&tmp));
    let seen = (report.recovered, report.warnings.len());
    let left = (entry.scratch.exists(), path.exists());
    unmount(&journal);
    // The scratch goes; the entry cannot, and is told.
    assert_eq!(
        (seen, left),
        ((1, 1), (false, true)),
        "{:?}",
        report.warnings
    );
}

#[test]
fn recovery_reads_the_boot_and_pid_namespace() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let stranger = Sleeper::new();
    // Another boot: every pid is someone else's now, and the scratch is still ours.
    let mut entry = Entry::new("run-rebooted", &tmp);
    entry.boot = "another-boot".into();
    entry.owner = (std::process::id(), identity(std::process::id()).1);
    fs::create_dir(&entry.scratch).unwrap();
    let path = entry.write(&journal, &[root(stranger.id())]);
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 1);
    assert!(stranger.alive(), "signalled across a boot");
    assert!(!entry.scratch.exists() && !path.exists());

    let mut entry = Entry::new("run-elsewhere", &tmp);
    entry.pid_ns += 1;
    fs::create_dir(&entry.scratch).unwrap();
    let path = entry.write(&journal, &[root(stranger.id())]);
    let report = recover(&journal, &ctx(&tmp));
    assert_eq!((report.recovered, report.warnings.len()), (0, 1));
    assert!(stranger.alive() && entry.scratch.exists() && path.exists());
    let held = format!("its scratch is {:?}", entry.scratch);
    let why = "other or an unreadable pid namespace; left alone";
    let said = &report.warnings[0];
    assert!(said.contains(why) && said.contains(&held), "{report:?}");
    fs::remove_file(&path).unwrap();

    // Without a boot id nothing tells a reboot from a live run.
    let mut entry = Entry::new("run-no-boot", &tmp);
    entry.boot = String::new();
    fs::create_dir(&entry.scratch).unwrap();
    let path = entry.write(&journal, &[root(stranger.id())]);
    let report = recover(&journal, &ctx(&tmp));
    assert!(entry.scratch.exists() && path.exists(), "{report:?}");
    let why = "cannot tell which boot wrote it";
    let held = format!("its scratch is {:?}", entry.scratch);
    let said = &report.warnings[0];
    assert!(said.contains(why) && said.contains(&held), "{report:?}");
    fs::remove_file(&path).unwrap();

    // A `/proc` that shows nothing proves nothing about a live owner.
    let mut entry = Entry::new("run-unseen", &tmp);
    entry.owner = (std::process::id(), identity(std::process::id()).1);
    let empty = dir_in(&tmp, "empty-proc");
    let partial = fake_proc(&tmp, "partial-proc");
    fs::remove_file(partial.join("self/stat")).unwrap();
    for proc_root in [empty, partial] {
        let path = entry.write(&journal, &[]);
        let mut context = ctx(&tmp);
        context.proc_root = proc_root;
        assert_eq!(recover(&journal, &context).recovered, 0);
        assert!(path.exists());
        fs::remove_file(&path).unwrap();
    }
}

/// A `/proc` with this host's boot id and pid namespace and no process in it.
fn fake_proc(tmp: &Path, name: &str) -> PathBuf {
    let proc_root = dir_in(tmp, name);
    fs::create_dir_all(proc_root.join("sys/kernel/random")).unwrap();
    fs::write(proc_root.join("sys/kernel/random/boot_id"), boot()).unwrap();
    fs::create_dir_all(proc_root.join("self/ns")).unwrap();
    symlink("/proc/self/ns/pid", proc_root.join("self/ns/pid")).unwrap();
    fs::write(proc_root.join("self/stat"), "").unwrap();
    proc_root
}

/// Kills the pid it holds, should recovery not have.
struct Stray(u32);

impl Drop for Stray {
    fn drop(&mut self) {
        if live(self.0) {
            let _ = Command::new("kill")
                .args(["-KILL", &self.0.to_string()])
                .status();
        }
    }
}

fn live(pid: u32) -> bool {
    read_stat(Path::new("/proc"), pid).is_some_and(|s| s.state != 'Z')
}

#[test]
fn recovery_kills_the_descendants_of_a_matched_process() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let sibling = Sleeper::new();
    let mut shell = Command::new("sh")
        .args(["-c", "sleep 120 & echo $!; wait"])
        .stdout(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut line = String::new();
    io::BufRead::read_line(
        &mut io::BufReader::new(shell.stdout.take().unwrap()),
        &mut line,
    )
    .unwrap();
    let child: u32 = line.trim().parse().unwrap();
    let _stray = Stray(child);
    let (pid, start, pgid) = identity(shell.id());
    let entry = Entry::new("run-tree", &tmp);
    entry.write(&journal, &[root((pid, start + 1, pgid))]);
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 0);
    assert!(live(pid) && live(child), "descendants of an unmatched pid");

    entry.write(&journal, &[root((pid, start, pgid))]);
    assert!(live(child));
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 1);
    let _ = shell.kill();
    let _ = shell.wait();
    assert!(!live(child), "an unjournaled child survived");
    assert!(sibling.alive(), "not a descendant");
}

#[test]
fn a_matched_process_that_cannot_be_killed_keeps_its_entry() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    // Past `pid_max`: the kernel holds no such process, so no signal reaches it, yet this
    // `/proc` shows it.
    let pid = 0x7fff_0000u32;
    let proc_root = fake_proc(&tmp, "proc");
    fs::create_dir(proc_root.join(pid.to_string())).unwrap();
    let stat = format!("{pid} (x) S 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 555 0 0\n");
    fs::write(proc_root.join(pid.to_string()).join("stat"), stat).unwrap();
    let mut entry = Entry::new("run-unkillable", &tmp);
    entry.owner = (pid + 1, 1);
    fs::create_dir(&entry.scratch).unwrap();
    let path = entry.write(&journal, &[root((pid, 555, pid))]);
    let mut context = ctx(&tmp);
    context.proc_root = proc_root;
    let report = recover(&journal, &context);
    assert_eq!((report.recovered, report.warnings.len()), (0, 1));
    assert!(report.warnings[0].contains("kill"), "{:?}", report.warnings);
    assert!(path.exists() && entry.scratch.exists());
}

fn isolated_entry(id: &str, tmp: &Path, journal: &Path) -> PathBuf {
    let mut entry = Entry::new(id, tmp);
    entry.tier = "isolated";
    entry.write(journal, &[json!({"v": 1, "type": "container", "id": "x"})])
}

#[test]
fn one_stuck_container_blocks_only_its_own_entry() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let mut made = Containers(Vec::new());
    let entries = ["a", "b"].map(|tag| {
        let run = format!("t{}-stuck-{tag}", std::process::id());
        let id = made.run(&["--label", &format!("blindhunk.run={run}")]);
        (isolated_entry(&run, &tmp, &journal), id)
    });
    let mut context = ctx(&tmp);
    // The first removal fails, whichever entry comes first.
    context.docker.program = script(
        &tmp.join("docker"),
        &format!(
            "case \"$1\" in rm) mkdir {} 2>/dev/null && exit 1;; esac\nexec docker \"$@\"",
            tmp.join("stuck").display()
        ),
    );
    let report = recover(&journal, &context);
    let warned = report.warnings.len();
    assert_eq!((report.recovered, warned), (1, 1), "{:?}", report.warnings);
    assert_eq!(entries.iter().filter(|(p, _)| p.exists()).count(), 1);
    assert_eq!(entries.iter().filter(|(_, id)| running(id)).count(), 1);
}

#[test]
fn an_unfinished_listing_keeps_the_entry() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let mut made = Containers(Vec::new());
    let run = format!("t{}-unread", std::process::id());
    let id = made.run(&["--label", &format!("blindhunk.run={run}")]);
    let path = isolated_entry(&run, &tmp, &journal);
    let mut context = ctx(&tmp);
    // Exits at once with its output still held open: what was read is not the whole listing.
    context.docker.program = script(
        &tmp.join("docker"),
        &format!(
            "case \"$1\" in ps) while [ -d '{}' ]; do sleep 0.1; done & exit 0;; esac\nexec docker \"$@\"",
            tmp.display()
        ),
    );
    let report = recover(&journal, &context);
    assert_eq!((report.recovered, report.warnings.len()), (0, 1));
    assert!(path.exists() && running(&id));
}

/// A removal the daemon has not finished leaves the container listed: the entry stays and says so,
/// and the run is counted once, by the start that sees the container gone.
#[test]
fn a_removal_still_in_progress_keeps_the_entry() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let path = isolated_entry("run-removing", &tmp, &journal);
    let scratch = tmp.join("bh-work-run-removing");
    fs::create_dir(&scratch).unwrap();
    let mut context = ctx(&tmp);
    // Listed before the `rm` and once after it, then gone.
    let (once, twice) = (tmp.join("once"), tmp.join("twice"));
    context.docker.program = script(
        &tmp.join("docker"),
        &format!(
            "case \"$1\" in\n\
             rm) echo 'Error response from daemon: removal of container abc123 is already in progress' >&2; exit 1;;\n\
             ps) [ -e {twice} ] && exit; [ -e {once} ] && : > {twice}; : > {once}; echo abc123;;\n\
             esac",
            once = once.display(),
            twice = twice.display(),
        ),
    );
    let report = recover(&journal, &context);
    assert_eq!(report.recovered, 0, "{report:?}");
    let said = report.warnings.join("\n");
    assert!(
        said.contains("still present")
            && said.contains("already in progress")
            && said.contains("bh-run-removing"),
        "{report:?}"
    );
    assert!(path.exists() && scratch.exists());
    let report = recover(&journal, &context);
    assert_eq!(
        (report.recovered, report.warnings.len()),
        (1, 0),
        "{report:?}"
    );
    assert!(!path.exists() && !scratch.exists());
}

#[test]
fn a_hung_docker_holds_recovery_briefly_and_leaves_no_client() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let pid_file = tmp.join("client");
    let hung = script(
        &tmp.join("docker"),
        &format!("echo $$ >> {}\nexec sleep 40", pid_file.display()),
    );
    let clients = || -> Vec<u32> {
        let text = fs::read_to_string(&pid_file).unwrap_or_default();
        text.lines().filter_map(|l| l.parse().ok()).collect()
    };
    let path = isolated_entry("run-hung-a", &tmp, &journal);
    let mut context = ctx(&tmp);
    context.cancel_cleanup = Context::default().cancel_cleanup;
    context.docker.limit = Context::default().docker.limit;
    context.docker.program = hung.clone();
    let seen = pid_file.clone();
    context.cancel = Arc::new(move || fs::metadata(&seen).is_ok_and(|m| m.len() > 0));
    let begun = Instant::now();
    let report = recover(&journal, &context);
    assert!(begun.elapsed() < Duration::from_secs(8), "cancel ignored");
    assert_eq!(report.recovered, 0);
    assert!(path.exists());
    assert_eq!(clients().len(), 1);
    assert!(!clients().into_iter().any(live), "a client was orphaned");

    // Not cancelled, both entries share one limit.
    fs::remove_file(&pid_file).unwrap();
    let second = isolated_entry("run-hung-b", &tmp, &journal);
    let mut context = ctx(&tmp);
    context.cancel_cleanup = Context::default().cancel_cleanup;
    context.docker.limit = Context::default().docker.limit;
    context.docker.program = hung;
    let begun = Instant::now();
    let report = recover(&journal, &context);
    let took = begun.elapsed();
    assert!((14..25).contains(&took.as_secs()), "{took:?}");
    assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
    for name in ["bh-run-hung-a", "bh-run-hung-b"] {
        let told = report.warnings.iter().any(|w| w.contains(name));
        assert!(told, "{name}: {:?}", report.warnings);
    }
    assert!(path.exists() && second.exists());
    assert_eq!(clients().len(), 1, "a second call to a hung daemon");
    assert!(!clients().into_iter().any(live), "a client was orphaned");
}

#[test]
fn recovery_removes_closed_and_deep_scratch() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let entry = Entry::new("run-closed", &tmp);
    let closed = entry.scratch.join("work/closed");
    fs::create_dir_all(&closed).unwrap();
    fs::write(closed.join("file"), "x").unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let mut deep = entry.scratch.join("work");
    for _ in 0..300 {
        deep.push("d");
    }
    fs::create_dir_all(&deep).unwrap();
    let path = entry.write(&journal, &[]);
    let report = recover(&journal, &ctx(&tmp));
    if entry.scratch.exists() {
        let _ = fs::set_permissions(&closed, fs::Permissions::from_mode(0o700));
    }
    assert_eq!(count(&report), 1);
    assert!(!entry.scratch.exists() && !path.exists());
}

#[test]
fn journal_keeps_the_entry_while_the_scratch_exists() {
    let (_tmp, tmp) = temp();
    let journal = Journal::new(tmp.join("journal"));
    let start = Start {
        run_id: "run-kept".into(),
        tier: Tier::TrustedLocal,
        temp_root: tmp.clone(),
        scratch: dir_in(&tmp, "bh-work-still-here"),
        container: None,
        label: None,
        daemon: None,
    };
    journal.on_start(&start).unwrap();
    journal.on_end();
    assert!(tmp.join("journal/run-kept.jsonl").exists());
}

/// How many entries the work directory holds at the moment the run is journaled.
#[derive(Default)]
struct AtStart(Mutex<Option<usize>>);

impl RunObserver for AtStart {
    fn on_start(&self, start: &Start) -> io::Result<()> {
        let held = fs::read_dir(start.scratch.join("work")).unwrap().count();
        *self.0.lock().unwrap() = Some(held);
        Ok(())
    }
}

#[test]
fn isolated_records_land_before_the_inputs_create_and_start() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = tmp.join("data/journal");
    let run = format!("t{}-order", std::process::id());
    let source = tmp.join("source");
    fs::write(&source, "x").unwrap();
    let mut plan = sh("cat in");
    plan.tier = Tier::Isolated;
    plan.mapping.image = Some(blindhunk_runner::plan::ImageRef(BUSYBOX.reference.into()));
    plan.inputs = vec![Input {
        rel: "in".into(),
        root: tmp.clone(),
        source,
    }];
    let mut context = ctx(&tmp);
    context.run_id = run.clone();
    context.observer = Some(Arc::new(Journal::new(journal.clone())));
    let file = journal.join(format!("{run}.jsonl"));
    context.docker.program = script(
        &tmp.join("docker"),
        &format!(
            "case \"$1\" in\ncreate) grep -q '\"type\":\"start\"' {file} || exit 1; grep -q '\"daemon\":\"{daemon}\"' {file} || exit 1;;\nstart) grep -q '\"type\":\"container\"' {file} || exit 1;;\nesac\nexec docker \"$@\"",
            file = file.display(),
            daemon = docker(&["info", "--format", "{{.ID}}"]).trim(),
        ),
    );
    let result = execute(&plan, &context);
    assert_eq!(result.termination, Termination::Exited(0));
    assert_eq!(result.stdout, b"x");

    let look = Arc::new(AtStart::default());
    context.observer = Some(look.clone());
    context.docker.program = "docker".into();
    assert_eq!(execute(&plan, &context).stdout, b"x");
    assert_eq!(
        *look.0.lock().unwrap(),
        Some(0),
        "inputs before the journal"
    );
}

#[test]
fn recovery_removes_the_staging_directory_the_start_record_names() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let staged = dir_in(&tmp, "bh-work-staged");
    let other = dir_in(&tmp, "bh-work-not-named");
    let named = |path: &Path, staging: &Path| amend(path, |r| r["staging"] = json!(staging));
    // With the scratch, one run; then with the staging directory alone.
    for (number, scratch) in [true, false].into_iter().enumerate() {
        let entry = Entry::new(&format!("run-staged-{number}"), &tmp);
        if scratch {
            fs::create_dir(&entry.scratch).unwrap();
        }
        fs::create_dir_all(staged.join("inside")).unwrap();
        let path = entry.write(&journal, &[]);
        named(&path, &staged);
        assert_eq!(count(&recover(&journal, &ctx(&tmp))), 1);
        assert!(!staged.exists() && !entry.scratch.exists() && !path.exists());
        assert!(other.exists(), "swept by prefix");
    }

    // Not what the CLI makes: left alone, and the entry with it.
    let elsewhere = dir_in(&tmp, "elsewhere");
    let plain = dir_in(&tmp, "plain");
    let deeper = dir_in(&elsewhere, "bh-work-deeper");
    let link = tmp.join("bh-work-link");
    symlink(&elsewhere, &link).unwrap();
    for (number, staging) in [plain, deeper, link].iter().enumerate() {
        let entry = Entry::new(&format!("run-odd-{number}"), &tmp);
        fs::create_dir(&entry.scratch).unwrap();
        let path = entry.write(&journal, &[]);
        named(&path, staging);
        let report = recover(&journal, &ctx(&tmp));
        assert_eq!((report.recovered, report.warnings.len()), (1, 1));
        assert!(
            report.warnings[0].contains("staging"),
            "{:?}",
            report.warnings
        );
        assert!(staging.exists() && elsewhere.exists() && path.exists());
        assert!(!entry.scratch.exists(), "the scratch still goes");
        fs::remove_file(&path).unwrap();
    }
}

#[test]
fn a_mount_under_the_staging_directory_stops_its_removal() {
    if !in_namespace("a_mount_under_the_staging_directory_stops_its_removal", "") {
        return;
    }
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let victim = dir_in(&tmp, "victim");
    fs::write(victim.join("keep"), "x").unwrap();
    let staged = dir_in(&tmp, "bh-work-staged");
    let target = dir_in(&staged, "mnt");
    bind(&victim, &target);
    let entry = Entry::new("run-mounted-staging", &tmp);
    let path = entry.write(&journal, &[]);
    amend(&path, |r| r["staging"] = json!(staged));
    let report = recover(&journal, &ctx(&tmp));
    assert_eq!((report.recovered, report.warnings.len()), (0, 1));
    assert!(
        report.warnings[0].contains("mount"),
        "{:?}",
        report.warnings
    );
    assert!(victim.join("keep").exists() && path.exists());
    unmount(&target);
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 1);
    assert!(!staged.exists() && !path.exists() && victim.join("keep").exists());
}

#[test]
fn journal_names_the_staging_directory_and_a_normal_end_does_not_wait_for_it() {
    let (_tmp, tmp) = temp();
    let dir = tmp.join("journal");
    let staged = dir_in(&tmp, "bh-work-staged");
    // As the CLI sees it where the temp directory is behind a symlink.
    let link = tmp.join("link");
    symlink(&tmp, &link).unwrap();
    let journal = Journal::new(dir.clone()).with_staging(&link.join("bh-work-staged"));
    let start = Start {
        run_id: "run-staged".into(),
        tier: Tier::TrustedLocal,
        temp_root: tmp.clone(),
        scratch: tmp.join("bh-work-gone"),
        container: None,
        label: None,
        daemon: None,
    };
    journal.on_start(&start).unwrap();
    let path = dir.join("run-staged.jsonl");
    let first = records(&fs::read_to_string(&path).unwrap()).remove(0);
    assert_eq!(first["staging"], json!(staged));
    journal.on_end();
    assert!(!path.exists() && staged.exists());
}

#[test]
fn a_cancel_ends_every_hung_docker_call() {
    if !docker_gate() {
        return;
    }
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = tmp.join("data/journal");
    let mut plan = sh("true");
    plan.tier = Tier::Isolated;
    plan.mapping.image = Some(blindhunk_runner::plan::ImageRef(BUSYBOX.reference.into()));
    for call in ["version", "image", "create"] {
        let run = format!("t{}-hung-{call}", std::process::id());
        let left = Labelled(run.clone());
        let hung = tmp.join(format!("hung-{call}"));
        let landed = tmp.join("landed");
        let (status, error) = (tmp.join("create-status"), tmp.join("create-error"));
        // The daemon may finish a `create` whose client is gone: this one does, 5 s later, past
        // the cleanup deadline.
        let late = match call {
            "create" => format!(
                "(sleep 5; docker create --pull never --label blindhunk.run={run} {image} true >/dev/null 2>{error}; s=$?; echo $s > {status}; [ $s -eq 0 ] && : > {landed}) </dev/null >/dev/null 2>&1 &",
                image = BUSYBOX.reference,
                error = error.display(),
                status = status.display(),
                landed = landed.display()
            ),
            _ => String::new(),
        };
        let mut context = ctx(&tmp);
        context.cancel_cleanup = Context::default().cancel_cleanup;
        context.docker.limit = Context::default().docker.limit;
        context.run_id = run.clone();
        context.observer = Some(Arc::new(Journal::new(journal.clone())));
        context.docker.program = script(
            &tmp.join(format!("docker-{call}")),
            &format!(
                "case \"$1\" in {call}) {late}\n: > {hung}\nexec sleep 40;; esac\nexec docker \"$@\"",
                hung = hung.display()
            ),
        );
        let raised: Arc<Mutex<Option<Instant>>> = Arc::default();
        let at = raised.clone();
        context.cancel = Arc::new(move || {
            let due = hung.exists();
            if due {
                at.lock().unwrap().get_or_insert_with(Instant::now);
            }
            due
        });
        let result = execute(&plan, &context);
        let raised = *raised.lock().unwrap();
        let took = raised
            .unwrap_or_else(|| panic!("{call}: {result:?}"))
            .elapsed();
        println!("cancel to return, hung {call}: {took:?}");
        assert!(took < Duration::from_secs(5), "{call}: {took:?}");
        assert_eq!(result.termination, Termination::Cancelled, "{call}");
        let path = journal.join(format!("{run}.jsonl"));
        if call != "create" {
            assert!(!path.exists() && left.ids().is_empty(), "{call}");
            continue;
        }
        assert!(path.exists(), "the entry is what catches a late container");
        let risks = &result.execution.residual_risks;
        let may = format!("`docker create` may still land as container bh-{run},");
        let may = |r: &String| r.contains(&may);
        assert!(risks.iter().any(may), "{risks:?}");
        // Bounded by the watchdog alone: a slow daemon is waited for, a refusal is told at once.
        while !landed.exists() {
            let code = fs::read_to_string(&status).unwrap_or_default();
            if code.ends_with('\n') && code != "0\n" {
                let why = fs::read_to_string(&error).unwrap_or_default();
                panic!("the late `docker create` exited {}: {why}", code.trim());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(left.ids().len(), 1, "nothing landed late");
        let (pid, start) = dead();
        amend(&path, |r| {
            r["owner"] = json!({"pid": pid, "starttime": start})
        });
        assert_eq!(count(&recover(&journal, &ctx(&tmp))), 1);
        assert!(left.ids().is_empty());
        // It never named a container, so the entry stays out its ten minutes all the same.
        assert!(path.exists());
    }
}

#[test]
fn runner_test_hooks_compiled_only_under_feature() {
    fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                sources(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    const GATES: [&str; 2] = [
        "#[cfg(any(test, feature = \"test-hooks\"))]",
        "#[cfg(feature = \"test-hooks\")]",
    ];
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for entry in fs::read_dir(crates).unwrap().flatten() {
        sources(&entry.path().join("src"), &mut files);
    }
    let mut found = std::collections::BTreeSet::new();
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        // Unit-test modules close each file.
        let shipped = text.split("\nmod tests {").next().unwrap();
        let lines: Vec<&str> = shipped.lines().collect();
        for (number, line) in lines.iter().enumerate() {
            for hook in [
                "BLINDHUNK_TEST_ABORT_AFTER_SPAWN",
                "BLINDHUNK_TEST_SPAWN_LOG",
            ] {
                if line.trim_start().starts_with("//") || !line.contains(hook) {
                    continue;
                }
                // The item holding the line is the nearest `fn` above it.
                let item = lines[..number]
                    .iter()
                    .rposition(|l| l.starts_with("fn ") || l.starts_with("pub fn "))
                    .unwrap_or_else(|| panic!("{}:{}", file.display(), number + 1));
                let gate = lines[item - 1];
                assert!(GATES.contains(&gate), "{}:{}", file.display(), number + 1);
                found.insert(hook);
            }
        }
    }
    assert_eq!(found.len(), 2, "{found:?}");
}

/// DEC-042: recovery finds and kills a process whose name is not UTF-8.
#[test]
fn recovery_finds_a_process_whose_name_is_not_utf8() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let program = tmp.join(OsStr::from_bytes(b"\xff\xfe"));
    // `cp`: a write descriptor held here would make the copy "Text file busy".
    let copy = Command::new("cp").arg("/bin/sleep").arg(&program).status();
    assert!(copy.unwrap().success());
    let spawned = Command::new(&program).arg("60").process_group(0).spawn();
    let mut child = Sleeper(spawned.unwrap());
    let pid = child.0.id();
    let stat = fs::read(format!("/proc/{pid}/stat")).unwrap();
    let stat = String::from_utf8_lossy(&stat);
    let fields: Vec<&str> = stat[stat.rfind(')').unwrap() + 1..]
        .split_whitespace()
        .collect();
    let id = (pid, fields[19].parse().unwrap(), fields[2].parse().unwrap());
    let journal = dir_in(&tmp, "journal");
    Entry::new("run-name", &tmp).write(&journal, &[root(id)]);
    assert_eq!(count(&recover(&journal, &ctx(&tmp))), 1);
    let ended = child.0.try_wait().unwrap();
    assert!(ended.is_some(), "the process survived recovery");
}

/// DEC-042: a record that exists but cannot be parsed counts as alive.
#[test]
fn recovery_keeps_an_entry_whose_process_record_cannot_be_parsed() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let proc_root = fake_proc(&tmp, "proc");
    dir_in(&proc_root, "4000000");
    fs::write(proc_root.join("4000000/stat"), "no record").unwrap();
    let journal = dir_in(&tmp, "journal");
    let entry = Entry::new("run-blind", &tmp);
    fs::create_dir(&entry.scratch).unwrap();
    let path = entry.write(&journal, &[root((4_000_000, 1, 4_000_000))]);
    let mut context = ctx(&tmp);
    context.proc_root = proc_root;
    let report = recover(&journal, &context);
    assert!(path.exists() && entry.scratch.exists(), "{report:?}");
    assert!(
        report.warnings[0].contains("cannot read the record of process 4000000"),
        "{:?}",
        report.warnings
    );
}

/// A journaled pid that another user now holds, unreadable as under `hidepid`, is not the run's.
#[test]
fn recovery_forgets_a_pid_that_another_user_reused() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let proc_root = fake_proc(&tmp, "proc");
    // Root owns `/proc`, and its `stat` is no process record.
    symlink("/proc", proc_root.join("4000000")).unwrap();
    assert_ne!(
        // SAFETY: no arguments and no failure mode.
        unsafe { libc::geteuid() },
        0,
        "run this test as an ordinary user"
    );
    let journal = dir_in(&tmp, "journal");
    let entry = Entry::new("run-reused", &tmp);
    let path = entry.write(&journal, &[root((4_000_000, 1, 4_000_000))]);
    let mut context = ctx(&tmp);
    context.proc_root = proc_root;
    let report = recover(&journal, &context);
    assert!(!path.exists(), "{report:?}");
}

/// An owner is this user's process: a pid that another user holds was reused. A uid that cannot
/// be read proves nothing.
#[test]
fn recovery_judges_an_unreadable_owner_by_its_uid() {
    let _watchdog = watchdog();
    assert_ne!(
        // SAFETY: no arguments and no failure mode.
        unsafe { libc::geteuid() },
        0,
        "run this test as an ordinary user"
    );
    // Root owns `/proc`, and its `stat` is no process record; the other target is its own name.
    for (target, gone) in [("/proc", true), ("4000000", false)] {
        let (_tmp, tmp) = temp();
        let proc_root = fake_proc(&tmp, "proc");
        symlink(target, proc_root.join("4000000")).unwrap();
        let journal = dir_in(&tmp, "journal");
        let mut entry = Entry::new("run-owner", &tmp);
        entry.owner = (4_000_000, 1);
        let path = entry.write(&journal, &[]);
        let mut context = ctx(&tmp);
        context.proc_root = proc_root;
        let report = recover(&journal, &context);
        assert_eq!(path.exists(), !gone, "{report:?}");
        let why = "kept: cannot tell whether its owner, process 4000000, is alive";
        let warned = report.warnings.iter().any(|w| w.contains(why));
        assert_eq!(warned, !gone, "{report:?}");
        let held = format!("its scratch is {:?}", entry.scratch);
        assert!(gone || report.warnings[0].contains(&held), "{report:?}");
    }
}

/// An entry that cannot be deleted is named with what it held, even when all of that is gone.
#[test]
fn recovery_names_what_an_undeletable_entry_held() {
    let _watchdog = watchdog();
    assert_ne!(
        // SAFETY: no arguments and no failure mode.
        unsafe { libc::geteuid() },
        0,
        "run this test as an ordinary user"
    );
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let entry = Entry::new("run-stuck", &tmp);
    fs::create_dir(&entry.scratch).unwrap();
    let path = entry.write(&journal, &[]);
    fs::set_permissions(&journal, fs::Permissions::from_mode(0o500)).unwrap();
    let report = recover(&journal, &ctx(&tmp));
    fs::set_permissions(&journal, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(path.exists() && !entry.scratch.exists(), "{report:?}");
    let held = format!("its scratch is {:?}", entry.scratch);
    let said = &report.warnings[0];
    assert!(
        said.contains("Permission denied") && said.contains(&held),
        "{report:?}"
    );
}

/// DEC-046: a container is looked for only on the daemon that holds it.
#[test]
fn recovery_keeps_the_entry_of_another_docker_daemon() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let path = isolated_entry("run-daemon", &tmp, &journal);
    amend(&path, |r| r["daemon"] = json!("aaaa"));
    let other = tmp.join("other-call");
    let mut context = ctx(&tmp);
    for (number, (info, why)) in [
        ("echo bbbb", "is on the Docker daemon \"aaaa\""),
        ("exit 1", "cannot tell which Docker daemon"),
    ]
    .into_iter()
    .enumerate()
    {
        let body = format!(
            "case \"$1\" in info) {info};; *) : > '{}';; esac",
            other.display()
        );
        context.docker.program = script(&tmp.join(format!("docker{number}")), &body);
        let report = recover(&journal, &context);
        assert!(path.exists() && !other.exists(), "{report:?}");
        assert!(report.warnings[0].contains(why), "{:?}", report.warnings);
    }
    // Asked at start and not told: only a daemon that lists the container may end the entry.
    amend(&path, |r| r["daemon"] = json!(""));
    context.docker.program = script(&tmp.join("docker-none"), "true");
    let report = recover(&journal, &context);
    assert!(path.exists(), "{report:?}");
    let why = &report.warnings[0];
    assert!(why.contains("was not recorded"), "{why}");
    assert!(why.contains(&format!("{path:?}")), "{why}");
    let scratch = tmp.join("bh-work-run-daemon");
    assert!(why.contains(&format!("scratch is {scratch:?}")), "{why}");
    let gone = tmp.join("removed");
    let listed = format!(
        "case \"$1\" in ps) [ -e '{m}' ] || echo ab;; rm) : > '{m}';; esac",
        m = gone.display()
    );
    context.docker.program = script(&tmp.join("docker-listed"), &listed);
    let report = recover(&journal, &context);
    assert!(!path.exists() && gone.exists(), "{report:?}");
}

/// DEC-047: another machine's entry is left alone, and so is one that only one side can name when
/// the boot differs.
#[test]
fn recovery_leaves_the_entry_of_another_machine() {
    let _watchdog = watchdog();
    let (_tmp, tmp) = temp();
    let journal = dir_in(&tmp, "journal");
    let mut entry = Entry::new("run-elsewhere", &tmp);
    fs::create_dir(&entry.scratch).unwrap();
    let staged = dir_in(&tmp, "bh-work-new\nline");
    for theirs in ["0123456789abcdef", ""] {
        entry.boot = "another boot".into();
        let path = entry.write(&journal, &[]);
        amend(&path, |r| {
            r["machine"] = json!(theirs);
            r["staging"] = json!(staged);
        });
        let report = recover(&journal, &ctx(&tmp));
        assert!(path.exists() && entry.scratch.exists(), "{report:?}");
        let why = &report.warnings[0];
        assert!(why.contains("another machine"), "{why}");
        for named in [&path, &entry.scratch, &staged] {
            assert!(why.contains(&format!("{named:?}")), "{why}");
        }
        assert!(!why.contains('\n'), "{why}");
    }
    // The same boot shows the same machine.
    entry.boot = boot();
    let path = entry.write(&journal, &[]);
    amend(&path, |r| r["machine"] = json!(""));
    let report = recover(&journal, &ctx(&tmp));
    assert!(!path.exists() && !entry.scratch.exists(), "{report:?}");
}
