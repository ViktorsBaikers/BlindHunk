//! Write-ahead run journal and orphan recovery. One `<dir>/<run id>.jsonl` per run holds its
//! `start` (before anything can run), its `root` (before the child is released), each descendant
//! and its container; argv, env and output never go in. The file is deleted once the run is
//! cleaned up, so what a later start finds belongs to a run that was not.

use crate::local::procfs::{self, Identity};
use crate::oci::{self, Unswept};
use crate::outcome::{RunObserver, Start};
use crate::plan::{Context, Tier};
use crate::scratch;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VERSION: u32 = 1;
/// A failed `docker create` can still land in the daemon: how long such an entry is kept.
const GRACE: Duration = Duration::from_secs(600);
const MAX_BYTES: u64 = 16 << 20;
/// How long one run's container cleanup may hold up the start of a command.
const DOCKER_WAIT: Duration = Duration::from_secs(15);
const DEATH_WAIT: Duration = Duration::from_secs(2);
/// Rounds of stopping what was found before looking for newer descendants.
const STOP_SWEEPS: usize = 10;

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Owner {
    pid: u32,
    starttime: u64,
}

#[derive(Serialize, Deserialize)]
struct Begin {
    run_id: String,
    owner: Owner,
    tier: String,
    /// Pids mean nothing after another boot, or in another pid namespace.
    boot: String,
    pid_ns: u64,
    /// A hash of the machine id, empty on a host without one: with the journal on a share, a
    /// different boot id is not a reboot. Absent only in an entry older than this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    machine: Option<String>,
    /// The id of the Docker daemon that holds `container`, empty when it did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daemon: Option<String>,
    temp_root: PathBuf,
    scratch: PathBuf,
    /// Where the caller staged this run's files, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staging: Option<PathBuf>,
    container: Option<String>,
    label: Option<String>,
    /// Seconds since the Unix epoch.
    at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Record {
    Start(Box<Begin>),
    Root {
        pid: u32,
        starttime: u64,
        pgid: u32,
    },
    Proc {
        pid: u32,
        starttime: u64,
        pgid: u32,
    },
    Container {
        id: String,
    },
    /// Appended by recovery: the run was counted, so no later start counts it again.
    Recovered,
}

#[derive(Serialize)]
struct Line<'a> {
    v: u32,
    #[serde(flatten)]
    record: &'a Record,
}

/// The lock on `file` is held as long as the run is, so no other process recovers it meanwhile.
struct Open {
    file: File,
    path: PathBuf,
    scratch: PathBuf,
    awaiting_container: bool,
}

impl Open {
    fn append(&mut self, record: &Record) -> io::Result<()> {
        let mut line = serde_json::to_vec(&Line { v: VERSION, record })?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        // `proc` records come from the poll thread and survive this process without a sync.
        if matches!(record, Record::Proc { .. }) {
            return Ok(());
        }
        self.file.sync_data()
    }
}

/// The observer that journals one run at a time under `dir`.
pub struct Journal {
    dir: PathBuf,
    staging: Option<PathBuf>,
    open: Mutex<Option<Open>>,
}

fn euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions.
    unsafe { libc::geteuid() }
}

/// Whoever can write the directory can name what recovery kills and deletes.
fn private_dir(dir: &Path) -> io::Result<()> {
    let meta = fs::metadata(dir)?;
    if meta.is_dir() && meta.uid() == euid() && meta.mode() & 0o022 == 0 {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "{} is not a directory only this user can write",
        dir.display()
    )))
}

fn boot_id(proc_root: &Path) -> Option<String> {
    let id = fs::read_to_string(proc_root.join("sys/kernel/random/boot_id")).ok()?;
    Some(id.trim().to_owned()).filter(|id| !id.is_empty())
}

/// FNV-1a of `/etc/machine-id`: the id is confidential and only its sameness matters here.
fn machine_id() -> Option<String> {
    let id = fs::read_to_string("/etc/machine-id").ok()?;
    let id = id.trim();
    // `uninitialized` and the like name no machine.
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let hash = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    });
    Some(format!("{hash:016x}"))
}

fn pid_namespace(proc_root: &Path) -> Option<u64> {
    fs::metadata(proc_root.join("self/ns/pid"))
        .ok()
        .map(|meta| meta.ino())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Journal {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            staging: None,
            open: Mutex::new(None),
        }
    }

    /// Names the `bh-work-` directory the caller staged the run's files in. The caller removes it
    /// after a run; recovery removes it with the scratch of a run whose process died.
    #[must_use]
    pub fn with_staging(mut self, staging: &Path) -> Self {
        // Recovery compares it as text with the temp root, which is canonical.
        let parent = staging.parent().and_then(|p| p.canonicalize().ok());
        self.staging = Some(match (parent, staging.file_name()) {
            (Some(parent), Some(name)) => parent.join(name),
            _ => staging.to_path_buf(),
        });
        self
    }

    fn lock(&self) -> MutexGuard<'_, Option<Open>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn create(&self, path: &Path) -> io::Result<File> {
        // Another run ending now removes the directory it emptied, at any step of this.
        let mut tries = 0;
        loop {
            let file = DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.dir)
                .and_then(|()| private_dir(&self.dir))
                .and_then(|()| {
                    OpenOptions::new()
                        .append(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(path)
                });
            tries += 1;
            match file.as_ref().map_err(io::Error::kind) {
                Err(io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists) if tries < 100 => {}
                _ => return file,
            }
        }
    }

    fn record(&self, record: &Record) -> io::Result<()> {
        match self.lock().as_mut() {
            Some(open) => open.append(record),
            None => Err(io::Error::other("the run was never journaled")),
        }
    }
}

impl RunObserver for Journal {
    fn on_start(&self, start: &Start) -> io::Result<()> {
        if !self.dir.is_absolute() {
            return Err(io::Error::other(
                "no journal directory: set BLINDHUNK_HOME to an absolute directory",
            ));
        }
        let pid = std::process::id();
        let starttime = procfs::read_stat(Path::new("/proc"), pid).map_or(0, |s| s.starttime);
        let boot = boot_id(Path::new("/proc"));
        let pid_ns = pid_namespace(Path::new("/proc"));
        if (starttime == 0 || boot.is_none() || pid_ns.is_none()) && cfg!(target_os = "linux") {
            return Err(io::Error::other(
                "cannot read this process's start time, boot id and pid namespace",
            ));
        }
        let path = self.dir.join(format!("{}.jsonl", start.run_id));
        let file = self.create(&path)?;
        file.lock()?;
        let mut open = Open {
            file,
            path,
            scratch: start.scratch.clone(),
            awaiting_container: start.label.is_some(),
        };
        open.append(&Record::Start(Box::new(Begin {
            run_id: start.run_id.clone(),
            owner: Owner { pid, starttime },
            tier: start.tier.as_str().into(),
            boot: boot.unwrap_or_default(),
            pid_ns: pid_ns.unwrap_or_default(),
            machine: Some(machine_id().unwrap_or_default()),
            daemon: start.daemon.clone(),
            temp_root: start.temp_root.clone(),
            scratch: start.scratch.clone(),
            staging: self.staging.clone(),
            container: start.container.clone(),
            label: start.label.clone(),
            at: now(),
        })))?;
        File::open(&self.dir)?.sync_all()?;
        *self.lock() = Some(open);
        Ok(())
    }

    fn on_root(&self, pid: u32, starttime: u64, pgid: u32) -> io::Result<()> {
        self.record(&Record::Root {
            pid,
            starttime,
            pgid,
        })
    }

    fn on_proc(&self, pid: u32, starttime: u64, pgid: u32) {
        // The hook cannot fail the run; a lost record only narrows what recovery can kill.
        let _ = self.record(&Record::Proc {
            pid,
            starttime,
            pgid,
        });
    }

    fn on_container(&self, id: &str) {
        if let Some(open) = self.lock().as_mut() {
            open.awaiting_container = false;
            let _ = open.append(&Record::Container { id: id.into() });
        }
    }

    fn on_poll(&self, tick: u64) {
        abort_after(tick);
    }

    fn on_end(&self) {
        let Some(open) = self.lock().take() else {
            return;
        };
        // A scratch still there was not cleaned up, and a failed `docker create` may still land.
        if open.awaiting_container || fs::symlink_metadata(&open.scratch).is_ok() {
            return;
        }
        let _ = fs::remove_file(&open.path);
        let _ = fs::remove_dir(&self.dir);
    }
}

/// Stands in for a crash mid-run: SIGKILL to this process at the given poll.
#[cfg(any(test, feature = "test-hooks"))]
fn abort_after(tick: u64) {
    let at = std::env::var("BLINDHUNK_TEST_ABORT_AFTER_SPAWN");
    if at.is_ok_and(|n| n.parse() == Ok(tick)) {
        // SAFETY: signals this process only.
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    }
}

#[cfg(not(any(test, feature = "test-hooks")))]
fn abort_after(_: u64) {}

#[derive(Debug, Default)]
pub struct RecoverReport {
    /// Runs of which this start was the first to remove something.
    pub recovered: u32,
    /// Entries left for a later start, each with the reason. Holds paths: escape before printing.
    pub warnings: Vec<String>,
}

/// Cleans up after every journaled run whose owner is dead: kills the processes that still match
/// their journaled start time and group and their descendants, removes the containers carrying
/// the run's label and the run's scratch, then the entry. What cannot be cleaned stays for the
/// next start. Only Linux can tell who is dead; elsewhere nothing is recovered.
pub fn recover(dir: &Path, ctx: &Context) -> RecoverReport {
    let mut report = RecoverReport::default();
    if !cfg!(target_os = "linux") {
        return report;
    }
    let entries = match private_dir(dir).and_then(|()| fs::read_dir(dir)) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                report.warnings.push(format!(
                    "journal not recovered: {e}; fix the owner or mode of that directory, or move aside what is not a directory, and never delete it"
                ));
            }
            return report;
        }
    };
    let mut docker_until = None;
    for entry in entries.flatten() {
        if (ctx.cancel)() {
            break;
        }
        let path = entry.path();
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.strip_suffix(".jsonl"))
            .filter(|id| oci::valid_id(id))
            .map(String::from)
        else {
            continue;
        };
        let recovered = &mut report.recovered;
        if let Err(why) = recover_one(&path, &id, ctx, &mut docker_until, recovered) {
            report.warnings.push(format!(
                "journal {path:?}: {why}; if this repeats, clean up what it names only when no run is using it, and delete the file"
            ));
        }
    }
    let _ = fs::remove_dir(dir);
    report
}

/// The complete records of a journal; a line the crash cut off has no newline and is dropped.
fn parse(bytes: &[u8]) -> Result<Vec<Record>, String> {
    let mut records = Vec::new();
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        if !line.ends_with(b"\n") {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if value["v"] != VERSION {
            return Err("unknown journal version; left alone".into());
        }
        records.extend(serde_json::from_value(value));
    }
    Ok(records)
}

/// True only on proof: no such process, another start time, a zombie, or a pid that another user
/// holds, as an owner is always this user's. An error says why nothing could be told.
fn owner_dead(proc_root: &Path, owner: Owner) -> Result<bool, String> {
    Ok(match procfs::record(proc_root, owner.pid) {
        Ok(Some(s)) => s.starttime != owner.starttime || s.state == 'Z',
        Ok(None) => proc_root.join("self/stat").exists(),
        Err(_) => {
            let dir = fs::metadata(proc_root.join(owner.pid.to_string())).map_err(|e| {
                format!(
                    "kept: cannot tell whether its owner, process {}, is alive: {e}",
                    owner.pid
                )
            })?;
            // SAFETY: no arguments and no failure mode.
            dir.uid() != unsafe { libc::geteuid() }
        }
    })
}

/// Kills the journaled processes that still match, with what descends from them now. True when
/// any was signalled, and why the entry must stay when one is still alive.
fn kill_matched(proc_root: &Path, records: &[Record]) -> (bool, Option<String>) {
    // A pid past `i32::MAX` would reach `kill` as a negative number, which names a group.
    let ours = |pid: u32| pid > 1 && i32::try_from(pid).is_ok() && pid != std::process::id();
    let mut targets: Vec<Identity> = Vec::new();
    // Journaled, but its record cannot be read: never signalled, and never taken for gone.
    let mut blind = None;
    for record in records {
        let (Record::Root {
            pid,
            starttime,
            pgid,
        }
        | Record::Proc {
            pid,
            starttime,
            pgid,
        }) = *record
        else {
            continue;
        };
        let matches = |s: procfs::Stat| s.starttime == starttime && s.pgid == pgid;
        match procfs::record(proc_root, pid) {
            Ok(Some(s)) if ours(pid) && matches(s) => targets.push(Identity {
                pid,
                starttime,
                pgid,
                session: 0,
            }),
            Err(_) if ours(pid) && procfs::own_since(proc_root, pid).is_some() => blind = Some(pid),
            _ => {}
        }
    }
    // Parent links are read while the parents live, and a stopped process forks no more.
    for _ in 0..STOP_SWEEPS {
        if targets.is_empty() {
            break;
        }
        for target in &targets {
            procfs::kill_identity(proc_root, target, libc::SIGSTOP);
        }
        let Ok(table) = procfs::list(proc_root) else {
            break;
        };
        let mut found = procfs::descendants(&table, &targets, None);
        found.retain(|id| ours(id.pid));
        if found.is_empty() {
            break;
        }
        targets.extend(found);
    }
    let mut signalled = Vec::new();
    for target in &targets {
        if procfs::kill_identity(proc_root, target, libc::SIGKILL) {
            signalled.push(*target);
        }
    }
    let alive = |id: &Identity| procfs::is_alive(proc_root, id);
    let end = Instant::now() + DEATH_WAIT;
    while signalled.iter().any(alive) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    let failed = targets
        .iter()
        .find(|id| alive(id))
        .map(|id| format!("could not kill process {}", id.pid))
        .or_else(|| blind.map(|pid| format!("cannot read the record of process {pid}")));
    (!signalled.is_empty(), failed)
}

/// Releases the lock by name, not only by closing: a child that another thread has just forked
/// still shares the descriptor, and would hold the lock until it execs.
struct Unlock<'a>(&'a File);

impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn recover_one(
    path: &Path,
    id: &str,
    ctx: &Context,
    docker_until: &mut Option<Instant>,
    recovered: &mut u32,
) -> Result<(), String> {
    // An entry that nothing is read from names nothing; its file name gives the container's name.
    let may_hold = |why: String| {
        format!(
            "{why}; it may still hold a container bh-{id}, a bh-work- scratch directory and processes in another pid namespace"
        )
    };
    let not = |what: &str, e: io::Error| may_hold(format!("cannot {what} it: {e}"));
    // No symlink is followed, a FIFO in the file's place does not block, and nothing is created.
    let open = |append| {
        OpenOptions::new()
            .read(true)
            .append(append)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    };
    // A read-only file is still recovered; only the `recovered` mark cannot be added to it.
    let file = match open(true).or_else(|e| match e.kind() {
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => open(false),
        _ => Err(e),
    }) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(not("open", e)),
    };
    let meta = file.metadata().map_err(|e| not("examine", e))?;
    if !meta.is_file() || meta.uid() != euid() || meta.mode() & 0o022 != 0 {
        return Err(may_hold(
            "not a private file of this user; left alone".into(),
        ));
    }
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(()),
        Err(TryLockError::Error(e)) => return Err(not("lock", e)),
    }
    let _held = Unlock(&file);
    // Another sweep finished this entry between the open and the lock.
    if file.metadata().map_err(|e| not("examine", e))?.nlink() == 0 {
        return Ok(());
    }
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| not("read", e))?;
    let unread = |why: &str| may_hold(format!("{why}; left alone"));
    if bytes.len() as u64 > MAX_BYTES {
        return Err(unread("too large"));
    }
    let records = parse(&bytes).map_err(may_hold)?;
    let Some(Record::Start(start)) = records.first() else {
        if bytes.contains(&b'\n') {
            return Err(unread("its start record cannot be read"));
        }
        // Cut off before anything could run, or being written right now.
        let age = meta.modified().ok().and_then(|at| at.elapsed().ok());
        if age.is_some_and(|age| age >= GRACE) {
            // It was cut off before anything ran, so it holds nothing.
            return remove_entry(path);
        }
        return Ok(());
    };
    // Told with every reason to keep the entry, for whoever has to delete by hand.
    let held = |why: &str| format!("{why}; {}", named(start));
    if start.run_id != id {
        return Err(held("names another run; left alone"));
    }
    let Some(boot) = boot_id(&ctx.proc_root).filter(|_| !start.boot.is_empty()) else {
        return Err(held("cannot tell which boot wrote it; left alone"));
    };
    // After another boot the owner is gone and every journaled pid is a stranger's.
    let same_boot = boot == start.boot;
    if let Some(theirs) = &start.machine {
        let ours = machine_id().unwrap_or_default();
        // A side without an id proves nothing: then only the same boot shows the same machine.
        if *theirs != ours && (!same_boot || !(theirs.is_empty() || ours.is_empty())) {
            return Err(held(
                "written on another machine, which has to recover it; left alone",
            ));
        }
    }
    if same_boot {
        if pid_namespace(&ctx.proc_root) != Some(start.pid_ns) {
            return Err(held(
                "written in another or an unreadable pid namespace; left alone",
            ));
        }
        if !owner_dead(&ctx.proc_root, start.owner).map_err(|e| held(&e))? {
            return Ok(());
        }
    }

    let (mut removed, mut failed) = if same_boot {
        kill_matched(&ctx.proc_root, &records)
    } else {
        (false, None)
    };
    let isolated = start.tier == Tier::Isolated.as_str();
    if isolated {
        // One limit for all the Docker work of this start.
        let until = docker_until.get_or_insert_with(|| Instant::now() + DOCKER_WAIT);
        // Another daemon has no such label, which says nothing about the container.
        let unrecorded = start.daemon.as_deref() == Some("");
        let elsewhere = start
            .daemon
            .as_ref()
            .filter(|_| !unrecorded)
            .and_then(|theirs| match oci::daemon_id(ctx, *until) {
                Ok(ours) if ours == *theirs => None,
                Ok(ours) => Some(format!(
                    "its container is on the Docker daemon {theirs:?}, not on this one \
                     ({ours:?}); point DOCKER_HOST or the docker context at it and run again"
                )),
                Err(e) => {
                    *until = Instant::now();
                    Some(format!(
                        "cannot tell which Docker daemon this is ({e}); start Docker daemon \
                         {theirs:?} or point DOCKER_HOST at it and run again"
                    ))
                }
            });
        let swept = match elsewhere {
            Some(why) => {
                failed = Some(why);
                Ok(false)
            }
            None => oci::sweep_by(ctx, id, *until),
        };
        // Which daemon ran it is not known, so only one that lists the container ends the entry.
        if unrecorded && matches!(swept, Ok(false)) {
            failed = Some(
                "the Docker daemon of its container was not recorded and this one does not list \
                 it; point DOCKER_HOST or the docker context at the one that ran it and run again"
                    .into(),
            );
        }
        match swept {
            Ok(any) => removed |= any,
            Err(unswept) => {
                // The other entries would only wait as long for the same answer.
                if matches!(unswept, Unswept::Daemon(_)) {
                    *until = Instant::now();
                }
                let e = unswept.into_error();
                failed = Some(format!("cannot remove its containers: {e}"));
            }
        }
    }
    if failed.is_none() {
        let dirs = [
            Some((&start.scratch, "scratch")),
            start.staging.as_ref().map(|d| (d, "staging directory")),
        ];
        let mut kept = Vec::new();
        for (dir, what) in dirs.into_iter().flatten() {
            match remove_dir(&start.temp_root, dir, what) {
                Ok(any) => removed |= any,
                Err(why) => kept.push(why),
            }
        }
        failed = (!kept.is_empty()).then(|| kept.join("; "));
    }
    let first = removed && !records.iter().any(|r| matches!(r, Record::Recovered));
    *recovered += u32::from(first);
    let named = records
        .iter()
        .any(|r| matches!(r, Record::Container { .. }));
    // Either way from the record's time, so a clock stepped far back does not keep it for ever.
    let waiting = isolated && !named && now().abs_diff(start.at) < GRACE.as_secs();
    if first && (failed.is_some() || waiting) {
        mark_recovered(&file, &bytes);
    }
    match failed {
        Some(why) => Err(held(&why)),
        None if waiting => Ok(()),
        None => remove_entry(path).map_err(|e| held(&e)),
    }
}

/// Deletes the entry at `path`, which another sweep may have deleted already.
fn remove_entry(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(format!("cannot delete it: {e}")),
        _ => Ok(()),
    }
}

/// What only the user can delete when the entry's machine or daemon never comes back.
fn named(start: &Begin) -> String {
    let staging = start.staging.as_ref();
    let staging = staging.map_or_else(String::new, |d| format!(", its staging directory {d:?}"));
    let container = start.container.as_ref();
    let container = container.map_or_else(String::new, |c| format!("its container is {c:?}, "));
    format!("{container}its scratch is {:?}{staging}", start.scratch)
}

/// Appends the `recovered` record to the locked entry `file`, which holds `bytes`. A record that
/// cannot be written is given up: the run is then counted again, never silently.
fn mark_recovered(mut file: &File, bytes: &[u8]) {
    let record = &Record::Recovered;
    let Ok(json) = serde_json::to_vec(&Line { v: VERSION, record }) else {
        return;
    };
    // A line the crash cut off is closed first, so that the record stands alone.
    let lead: &[u8] = if bytes.ends_with(b"\n") { b"" } else { b"\n" };
    let line = [lead, &json, b"\n"].concat();
    // An entry over the size limit would never be read again.
    if (bytes.len() + line.len()) as u64 <= MAX_BYTES {
        let _ = file.write_all(&line).and_then(|()| file.sync_data());
    }
}

/// Removes the run's scratch or staging directory when it is what the runner and its caller make:
/// a real `bh-work-` directory of this user directly under the temp root. True when it was there.
fn remove_dir(temp_root: &Path, dir: &Path, what: &str) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("cannot read its {what}: {e}")),
    };
    // Compared as text: a trailing `/` or `/.` would make `lstat` follow a link.
    let named = dir.file_name().is_some_and(|n| {
        n.as_encoded_bytes().starts_with(b"bh-work-")
            && temp_root.join(n).as_os_str() == dir.as_os_str()
    });
    let placed =
        temp_root.is_absolute() && temp_root.canonicalize().is_ok_and(|real| real == temp_root);
    if !(named && placed && meta.is_dir() && meta.uid() == euid()) {
        return Err(format!(
            "{} is not a {what} of this run; left alone",
            dir.display()
        ));
    }
    scratch::remove_tree(dir).map_err(|e| format!("cannot remove its {what}: {e}"))?;
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        _ => Err(format!("its {what} is still there")),
    }
}
