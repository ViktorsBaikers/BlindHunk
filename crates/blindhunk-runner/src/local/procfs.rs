//! `/proc` process identities. On a host without `/proc` every read fails, so the callers that
//! need it are gated on Linux.

use std::collections::HashSet;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::SystemTime;

/// A process is told apart from a later reuse of its pid by its start time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Identity {
    pub pid: u32,
    pub starttime: u64,
    pub pgid: u32,
    pub session: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub state: char,
    pub ppid: u32,
    pub pgid: u32,
    pub session: u32,
    /// `utime` plus `stime`, in clock ticks.
    pub cpu_ticks: u64,
    /// `cutime` plus `cstime`: the CPU time of the children this process waited for (and of
    /// theirs, which they waited for in turn), in clock ticks.
    pub child_ticks: u64,
    pub starttime: u64,
}

/// Which orphans a scan may take: those reparented to `me` that sit in a session of a tracked
/// process and not in `my_session`. A child of this process that no run started never matches.
#[derive(Clone, Copy, Debug)]
pub struct Adopt {
    pub me: u32,
    pub my_session: u32,
}

impl Stat {
    pub fn identity(&self, pid: u32) -> Identity {
        Identity {
            pid,
            starttime: self.starttime,
            pgid: self.pgid,
            session: self.session,
        }
    }
}

/// Parses `/proc/<pid>/stat`. `comm` can hold spaces and `)`, so fields are read after the last `)`.
pub fn parse_stat(text: &str) -> Option<Stat> {
    let mut fields = text[text.rfind(')')? + 1..].split_ascii_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse().ok()?;
    let pgid = fields.next()?.parse().ok()?;
    let session = fields.next()?.parse().ok()?;
    // Skip tty_nr .. cmajflt (fields 7..=13); utime and stime are fields 14 and 15.
    let utime: u64 = fields.nth(7)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    let cutime: u64 = fields.next()?.parse().ok()?;
    let cstime: u64 = fields.next()?.parse().ok()?;
    // Skip priority .. itrealvalue (fields 18..=21); the next is starttime (field 22).
    let starttime = fields.nth(4)?.parse().ok()?;
    Some(Stat {
        state,
        ppid,
        pgid,
        session,
        cpu_ticks: utime.saturating_add(stime),
        child_ticks: cutime.saturating_add(cstime),
        starttime,
    })
}

/// What `/proc` says of `pid`: `None` only when there is no such process, an error when its record
/// is there and cannot be read or parsed.
pub fn record(proc_root: &Path, pid: u32) -> io::Result<Option<Stat>> {
    // Bytes: a process name is not always UTF-8, and it never reaches past the last `)`.
    match std::fs::read(proc_root.join(pid.to_string()).join("stat")) {
        Ok(bytes) => parse_stat(&String::from_utf8_lossy(&bytes))
            .map(Some)
            .ok_or_else(|| io::ErrorKind::InvalidData.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The record that names an identity; `None` also when it cannot be read.
pub fn read_stat(proc_root: &Path, pid: u32) -> Option<Stat> {
    record(proc_root, pid).ok().flatten()
}

/// Process ids with their records.
type Table = Vec<(u32, Stat)>;

/// A process whose record cannot be read, told apart from a later one on its pid by when its
/// `/proc` directory was made.
pub(crate) type Unreadable = (u32, SystemTime);

/// When `/proc/<pid>` was made, if it belongs to this user. Another user's process is none of a
/// run's, and `hidepid` makes its record unreadable.
pub(crate) fn own_since(proc_root: &Path, pid: u32) -> Option<SystemTime> {
    // SAFETY: no arguments and no failure mode.
    let me = unsafe { libc::geteuid() };
    let dir = std::fs::metadata(proc_root.join(pid.to_string())).ok()?;
    (dir.uid() == me).then(|| dir.modified().ok()).flatten()
}

/// Every process under `proc_root`; fails when the directory cannot be read.
pub fn list(proc_root: &Path) -> io::Result<Vec<(u32, Stat)>> {
    list_all(proc_root).map(|(table, _)| table)
}

/// `list`, with the processes of this user whose record cannot be read or parsed.
pub(crate) fn list_all(proc_root: &Path) -> io::Result<(Table, Vec<Unreadable>)> {
    let (mut table, mut unreadable) = (Vec::new(), Vec::new());
    for entry in std::fs::read_dir(proc_root)? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        match record(proc_root, pid) {
            Ok(Some(stat)) => table.push((pid, stat)),
            Ok(None) => {}
            Err(_) => unreadable.extend(own_since(proc_root, pid).map(|at| (pid, at))),
        }
    }
    Ok((table, unreadable))
}

/// True unless the mount table shows a `/proc` that hides no process: a table that cannot be read
/// or parsed proves nothing.
pub(crate) fn hides(proc_root: &Path) -> bool {
    std::fs::read(proc_root.join("self/mountinfo")).map_or(true, |text| hides_in(&text))
}

fn hides_in(mountinfo: &[u8]) -> bool {
    let text = String::from_utf8_lossy(mountinfo);
    // The last mount on `/proc` is the one on top.
    let options = text.lines().rev().find_map(|line| {
        let (mount, fs) = line.split_once(" - ")?;
        let mut mount = mount.split(' ').skip(4);
        let (point, per_mount) = (mount.next()?, mount.next()?);
        let mut fs = fs.split(' ');
        let (kind, _, per_fs) = (fs.next()?, fs.next()?, fs.next()?);
        (point == "/proc" && kind == "proc").then_some([per_mount, per_fs])
    });
    options.is_none_or(|options| {
        let mut options = options.iter().flat_map(|o| o.split(','));
        options.any(|o| {
            o.strip_prefix("hidepid=")
                .is_some_and(|v| !matches!(v, "0" | "off"))
        })
    })
}

/// Processes in `table` outside `tracked` whose parent chain reaches a tracked process. With
/// `adopt`, a process reparented to this one also counts when it is an orphan of a tracked tree
/// (see [`Adopt`]); its own descendants follow.
pub fn descendants(
    table: &[(u32, Stat)],
    tracked: &[Identity],
    adopt: Option<Adopt>,
) -> Vec<Identity> {
    let known: HashSet<(u32, u64)> = tracked.iter().map(|t| (t.pid, t.starttime)).collect();
    let sessions: HashSet<u32> = tracked.iter().map(|t| t.session).collect();
    let is_known = |pid: u32, stat: &Stat| known.contains(&(pid, stat.starttime));
    let mut parents: HashSet<u32> = table
        .iter()
        .filter(|(pid, stat)| is_known(*pid, stat))
        .map(|(pid, _)| *pid)
        .collect();
    let reaches = |parents: &HashSet<u32>, stat: &Stat| match adopt {
        Some(a) if stat.ppid == a.me => {
            stat.session != a.my_session && sessions.contains(&stat.session)
        }
        _ => parents.contains(&stat.ppid),
    };
    let mut found = Vec::new();
    loop {
        let before = found.len();
        for (pid, stat) in table {
            if !is_known(*pid, stat) && !parents.contains(pid) && reaches(&parents, stat) {
                parents.insert(*pid);
                found.push(stat.identity(*pid));
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

/// Children of `me` outside `my_session` that started at or after `since`: the processes of a
/// finished batch of runs that escaped every session the runs tracked.
pub fn strays(table: &[(u32, Stat)], me: u32, my_session: u32, since: u64) -> Vec<Identity> {
    table
        .iter()
        .filter(|(_, s)| s.ppid == me && s.session != my_session && s.starttime >= since)
        .map(|(pid, s)| s.identity(*pid))
        .collect()
}

/// Resident set size in bytes from `statm`.
pub fn rss_bytes(proc_root: &Path, pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(proc_root.join(pid.to_string()).join("statm")).ok()?;
    let pages: u64 = text.split_ascii_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: `sysconf` reads a constant.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    Some(pages.saturating_mul(page))
}

/// True while the identity may be a live (not zombie) process: its record matches, or cannot be
/// read.
pub fn is_alive(proc_root: &Path, id: &Identity) -> bool {
    record(proc_root, id.pid).map_or(true, |s| s.is_some_and(|s| same(&s, id)))
}

fn same(stat: &Stat, id: &Identity) -> bool {
    stat.starttime == id.starttime && stat.state != 'Z'
}

/// Signals the process only when its start time still matches; true when a signal was sent.
/// Through a pidfd where the kernel has one, so a pid reused after the check is not signalled.
pub fn kill_identity(proc_root: &Path, id: &Identity, signal: i32) -> bool {
    let pid = id.pid as libc::pid_t;
    // Only a record that was read proves whose pid it is.
    let proven = || read_stat(proc_root, id.pid).is_some_and(|s| same(&s, id));
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `pidfd_open` takes only integers.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd >= 0 {
            // SAFETY: `fd` is a fresh descriptor that nothing else owns.
            let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
            // The descriptor holds whatever had the pid just now, so the check is of that process.
            let info = std::ptr::null::<libc::siginfo_t>();
            // SAFETY: an open pidfd, a signal number, no `siginfo` and no flags.
            let send = || unsafe {
                libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), signal, info, 0)
            };
            if !proven() {
                return false;
            }
            if send() == 0 {
                return true;
            }
        }
        // Only a kernel or sandbox without the calls falls back. A process this user may not
        // signal gives `EPERM` too, and then `kill` fails as well.
        let error = io::Error::last_os_error().raw_os_error();
        if !matches!(error, Some(libc::ENOSYS | libc::EPERM)) {
            return false;
        }
    }
    // SAFETY: plain `kill` on a pid whose identity was just re-checked.
    proven() && unsafe { libc::kill(pid, signal) } == 0
}

/// Clock ticks per second, the unit of the `/proc` CPU times.
pub fn clock_ticks_per_second() -> u64 {
    // SAFETY: `sysconf` reads a constant.
    u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).map_or(100, |t| t.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidepid_is_read_from_the_proc_mount() {
        let proc = |options: &str| {
            format!("25 30 0:23 / /proc rw,nosuid,noexec shared:12 - proc proc {options}\n")
        };
        for options in ["rw", "rw,gid=5", "rw,hidepid=0", "rw,hidepid=off"] {
            assert!(!hides_in(proc(options).as_bytes()), "{options}");
        }
        for options in [
            "rw,hidepid=1",
            "rw,hidepid=2",
            "rw,hidepid=invisible",
            "rw,gid=5,hidepid=ptraceable",
            "rw,hidepid=noaccess",
        ] {
            assert!(hides_in(proc(options).as_bytes()), "{options}");
        }
        assert!(!hides_in((proc("rw,hidepid=2") + &proc("rw")).as_bytes()));
        for unknown in [
            "",
            "25 30 0:23 / /proc rw\n",
            "24 30 0:22 / /sys rw - sysfs sysfs rw\n",
        ] {
            assert!(hides_in(unknown.as_bytes()), "{unknown}");
        }
    }

    #[test]
    fn stat_parses_comm_with_parens() {
        let line = "4242 (we ) (ird) S 7 99 98 0 -1 0 0 0 0 0 30 12 5 2 20 0 1 0 123456 4096 100 18446744073709551615\n";
        let want = Stat {
            state: 'S',
            ppid: 7,
            pgid: 99,
            session: 98,
            cpu_ticks: 42,
            child_ticks: 7,
            starttime: 123_456,
        };
        assert_eq!(parse_stat(line), Some(want));
        assert_eq!(parse_stat("4242 (x"), None);
        assert_eq!(parse_stat("4242 (x) S 7"), None);
    }

    #[test]
    fn descendants_follow_parents_and_adopt_only_orphans_of_tracked_sessions() {
        let stat = |ppid, session, starttime| Stat {
            state: 'S',
            ppid,
            pgid: session,
            session,
            cpu_ticks: 0,
            child_ticks: 0,
            starttime,
        };
        let root = Identity {
            pid: 10,
            starttime: 5,
            pgid: 10,
            session: 10,
        };
        // 11 child of root, 12 grandchild, 13 a stranger's child, 14 an orphan in the root's
        // session, 15 a child of pid 1 (this process) in a session no run tracks, 16 a child of
        // pid 1 in this process's own session, 17 a setsid grandchild's orphan (session 12).
        let table = [
            (10, stat(1, 10, 5)),
            (11, stat(10, 10, 6)),
            (12, stat(11, 12, 7)),
            (13, stat(99, 13, 8)),
            (14, stat(1, 10, 9)),
            (15, stat(1, 15, 10)),
            (16, stat(1, 1, 11)),
            (17, stat(1, 12, 12)),
        ];
        let pids = |found: Vec<Identity>| found.iter().map(|i| i.pid).collect::<Vec<_>>();
        assert_eq!(pids(descendants(&table, &[root], None)), [11, 12]);
        let adopt = Some(Adopt {
            me: 1,
            my_session: 1,
        });
        let tracked = [root, table[2].1.identity(12)];
        assert_eq!(pids(descendants(&table, &tracked, adopt)), [11, 14, 17]);
        let stale = Identity {
            starttime: 4,
            ..root
        };
        assert!(descendants(&table, &[stale], None).is_empty());
        assert_eq!(pids(strays(&table, 1, 1, 10)), [15, 17]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_live_process_state() {
        let proc_root = Path::new("/proc");
        let me = std::process::id();
        let stat = read_stat(proc_root, me).unwrap();
        // SAFETY: `getppid` has no preconditions.
        assert_eq!(stat.ppid, unsafe { libc::getppid() } as u32);
        let id = stat.identity(me);
        assert!(is_alive(proc_root, &id));
        assert!(!kill_identity(
            proc_root,
            &Identity { starttime: 1, ..id },
            0
        ));
        assert!(kill_identity(proc_root, &id, 0));
        assert!(rss_bytes(proc_root, me).unwrap() > 0);
        assert!(list(proc_root).unwrap().iter().any(|(pid, _)| *pid == me));
        assert!(list(Path::new("/nonexistent/proc")).is_err());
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

    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_pidfd_signal_falls_back_to_kill() {
        let proc_root = Path::new("/proc");
        for errno in [libc::ENOSYS, libc::EPERM] {
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let id = read_stat(proc_root, child.id())
                .unwrap()
                .identity(child.id());
            // The filter binds the thread that sets it, so each case has its own.
            let denied = std::thread::spawn(move || {
                refuse(libc::SYS_pidfd_send_signal, errno);
                refuse(libc::SYS_kill, libc::EPERM);
                kill_identity(proc_root, &id, libc::SIGKILL)
            });
            let denied = denied.join().unwrap();
            let sent = std::thread::spawn(move || {
                refuse(libc::SYS_pidfd_send_signal, errno);
                kill_identity(proc_root, &id, libc::SIGKILL)
            });
            let sent = sent.join().unwrap();
            if !sent {
                let _ = child.kill();
            }
            let status = child.wait().unwrap();
            assert!(!denied, "a refused kill counts as a failed one");
            assert!(sent, "errno {errno}: nothing was signalled");
            assert_eq!(
                std::os::unix::process::ExitStatusExt::signal(&status),
                Some(libc::SIGKILL)
            );
        }
    }
}
