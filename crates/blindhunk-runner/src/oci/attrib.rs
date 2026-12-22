//! Cap attribution from evidence: the container's cgroup v2 event files on the host and `df` of
//! its tmpfs mounts. A source that cannot be read is never read as "under the cap".

use crate::local::procfs;
use crate::outcome::Cap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Every file read here is a few hundred bytes.
const READ_CAP: u64 = 4096;
/// One tmpfs page: a write that ran out of space can leave less than one unused.
const BLOCK: u64 = 4096;
const FULL: &[u8] = b"no space left on device";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Events {
    pub oom_kill: u64,
    pub pids_max: u64,
}

/// One `df` row: 1 KiB blocks or inodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Df {
    pub used: u64,
    pub free: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Attribution {
    Clear,
    Exceeded(Cap),
    Unobservable(String),
}

/// The reason for a source that cannot be read, with the check that fixes it.
pub fn unobservable(what: &str) -> String {
    format!(
        "isolated cap attribution needs a readable cgroup v2 hierarchy: cannot read {what}; \
         stat -f -c %T /sys/fs/cgroup must print cgroup2fs"
    )
}

fn read(path: &Path) -> Result<String, String> {
    let fail = |why: String| unobservable(&format!("{} ({why})", path.display()));
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(READ_CAP + 1).read_to_string(&mut text))
        .map_err(|e| fail(e.to_string()))?;
    if text.len() as u64 > READ_CAP {
        return Err(fail("too long".into()));
    }
    Ok(text)
}

/// The value of `key` in a flat keyed cgroup file.
fn keyed(path: &Path, key: &str) -> Result<u64, String> {
    read(path)?
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(' ')?.parse().ok())
        .ok_or_else(|| unobservable(&format!("{} (no {key} count)", path.display())))
}

/// `oom_kill` of `memory.events` and `max` of `pids.events` under the container's cgroup.
pub fn read_events(dir: &Path) -> Result<Events, String> {
    Ok(Events {
        oom_kill: keyed(&dir.join("memory.events"), "oom_kill")?,
        pids_max: keyed(&dir.join("pids.events"), "max")?,
    })
}

/// The host cgroup directory of the container whose main process is `pid`. The path must name the
/// container `id`: a pid that was reused, or belongs to another pid namespace, is never read.
pub fn cgroup_dir(
    proc_root: &Path,
    cgroup_root: &Path,
    pid: &str,
    id: &str,
) -> Result<PathBuf, String> {
    if !pid.trim().parse::<u32>().is_ok_and(|pid| pid > 0) {
        // What was printed is not repeated: it is whatever `docker inspect` said.
        return Err(unobservable(&format!(
            "{}/<pid>/cgroup (no container pid)",
            proc_root.display()
        )));
    }
    let file = proc_root.join(pid.trim()).join("cgroup");
    // A hidden `/proc` keeps the file from this user while the cgroup hierarchy is fine.
    let text = read(&file).map_err(|why| {
        if !procfs::hides(proc_root) {
            return why;
        }
        format!(
            "isolated cap attribution cannot read {}: /proc hides processes on this host (hidepid); mount /proc with a gid= option for a group that you are in, or without hidepid",
            file.display()
        )
    })?;
    text.lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .filter(|rel| rel.contains(id) && rel.split('/').all(|part| part != ".."))
        .map(|rel| cgroup_root.join(rel))
        .ok_or_else(|| {
            unobservable(&format!(
                "{} (no cgroup v2 entry for the container)",
                file.display()
            ))
        })
}

/// The rows of `df -P` (`column` `1024-blocks`) or `df -Pi` (`Inodes`) for `mounts`, in order.
/// Anything but a header and those rows is `None`.
pub fn parse_df(out: &[u8], column: &str, mounts: &[&str]) -> Option<Vec<Df>> {
    let mut lines = std::str::from_utf8(out).ok()?.lines();
    if lines.next()?.split_whitespace().nth(1) != Some(column) {
        return None;
    }
    let rows: Option<Vec<Df>> = mounts
        .iter()
        .map(|mount| {
            let fields: Vec<&str> = lines.next()?.split_whitespace().collect();
            let [_, _, used, free, _, at] = fields[..] else {
                return None;
            };
            (at == *mount).then_some(Df {
                used: used.parse().ok()?,
                free: free.parse().ok()?,
            })
        })
        .collect();
    rows.filter(|_| lines.next().is_none())
}

/// Judges a run that ended by itself. `mounts` are the writable tmpfs mounts with their byte
/// limits; `files` is the inode limit of each. `df` runs `df <flag> <mounts>` in the container and
/// is not called once the cgroup already shows a breach: a container at its process limit refuses
/// it.
pub fn attribute(
    cgroup: Result<&Path, &str>,
    mut df: impl FnMut(&str) -> Result<Vec<u8>, String>,
    mounts: &[(&str, u64)],
    files: u64,
    output: [&[u8]; 2],
) -> Attribution {
    let events = match cgroup.map_err(String::from).and_then(read_events) {
        Ok(events) => events,
        Err(why) => return Attribution::Unobservable(why),
    };
    if events.oom_kill > 0 {
        return Attribution::Exceeded(Cap::Memory);
    }
    if events.pids_max > 0 {
        return Attribution::Exceeded(Cap::Processes);
    }
    let names: Vec<&str> = mounts.iter().map(|(at, _)| *at).collect();
    let shown = names.join(" ");
    let mut usage = |flag: &str, column: &str| {
        let fail = |why: String| {
            format!("isolated cap attribution failed: df {flag} {shown} in the container: {why}")
        };
        let out = df(flag).map_err(fail)?;
        parse_df(&out, column, &names).ok_or_else(|| fail("malformed output".into()))
    };
    let both = usage("-P", "1024-blocks").and_then(|b| Ok((b, usage("-Pi", "Inodes")?)));
    let (blocks, inodes) = match both {
        Ok(both) => both,
        Err(why) => return Attribution::Unobservable(why),
    };
    let over_bytes = blocks.iter().zip(mounts).any(|(row, (_, limit))| {
        let bytes = row.used.saturating_mul(1024);
        bytes > 0 && bytes.saturating_add(BLOCK) >= *limit
    });
    if over_bytes {
        return Attribution::Exceeded(Cap::ScratchBytes);
    }
    if inodes.iter().any(|row| row.used.saturating_add(1) >= files) {
        return Attribution::Exceeded(Cap::ScratchFiles);
    }
    let said_full = output.iter().any(|out| {
        out.windows(FULL.len())
            .any(|w| w.eq_ignore_ascii_case(FULL))
    });
    if said_full && blocks.iter().chain(&inodes).all(|row| row.free > 0) {
        return Attribution::Unobservable(format!(
            "the output reports No space left on device but {shown} have free space, \
             so the scratch caps cannot be checked"
        ));
    }
    Attribution::Clear
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCKS: &str = "Filesystem 1024-blocks Used Available Capacity Mounted on\n";
    const INODES: &str = "Filesystem Inodes IUsed IFree IUse% Mounted on\n";

    #[test]
    fn parses_events_and_df() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        let err = read_events(dir).unwrap_err();
        assert!(
            err.contains("memory.events") && err.contains("cgroup2fs"),
            "{err}"
        );
        write(
            "memory.events",
            "low 0\nmax 43\noom 1\noom_kill 2\noom_group_kill 0\n",
        );
        write("pids.events", "max 5\n");
        assert_eq!(
            read_events(dir),
            Ok(Events {
                oom_kill: 2,
                pids_max: 5
            })
        );
        for bad in [
            "",
            "maximum 1\n",
            "max x\n",
            "max -1\n",
            &"max 0\n".repeat(1000),
        ] {
            write("pids.events", bad);
            assert!(
                read_events(dir).unwrap_err().contains("pids.events"),
                "{bad:?}"
            );
        }

        let row = |head: &str, row: &str| format!("{head}{row}\n").into_bytes();
        let ok = row(BLOCKS, "tmpfs 1024 1000 24 98% /scratch");
        let one = Df {
            used: 1000,
            free: 24,
        };
        let parsed = |column, mounts: &[&str]| parse_df(&ok, column, mounts);
        assert_eq!(parsed("1024-blocks", &["/scratch"]), Some(vec![one]));
        assert_eq!(parsed("Inodes", &["/scratch"]), None);
        assert_eq!(parsed("1024-blocks", &["/tmp"]), None);
        assert_eq!(parsed("1024-blocks", &["/scratch", "/dev/shm"]), None);
        for bad in [
            "garbage\n".into(),
            BLOCKS.into(),
            format!("{BLOCKS}tmpfs 1 x 1 0% /scratch\n"),
            format!("{BLOCKS}tmpfs 1 0 1 0% /scratch\ntmpfs 1 0 1 0% /scratch\n"),
        ] {
            assert_eq!(
                parse_df(bad.as_bytes(), "1024-blocks", &["/scratch"]),
                None,
                "{bad}"
            );
        }

        // The cgroup path must be the container's own.
        std::fs::create_dir(dir.join("7")).unwrap();
        let cgroup = |line: &str, pid: &str| {
            std::fs::write(dir.join("7/cgroup"), line).unwrap();
            cgroup_dir(dir, Path::new("/cg"), pid, "abc")
        };
        assert_eq!(
            cgroup("0::/system.slice/docker-abc.scope\n", "7"),
            Ok("/cg/system.slice/docker-abc.scope".into())
        );
        // What `docker inspect` printed is not repeated.
        let why = cgroup("0::/docker/abc\n", "not-a-pid").unwrap_err();
        assert!(
            why.contains("no container pid") && !why.contains("not-a-pid"),
            "{why}"
        );
        for (line, pid) in [
            ("0::/system.slice/docker-def.scope\n", "7"),
            ("0::/../docker-abc.scope\n", "7"),
            ("1:memory:/docker/abc\n", "7"),
            ("0::/docker/abc\n", "0"),
            ("0::/docker/abc\n", "../7"),
        ] {
            assert!(cgroup(line, pid).is_err(), "{line:?} {pid}");
        }

        write("pids.events", "max 0\n");
        write("memory.events", "oom_kill 0\n");
        let mounts = [("/s", 1 << 20), ("/m", 1 << 19)];
        let judge = |used: [u64; 2], inodes: [u64; 2], output: &str| {
            let df = |flag: &str| {
                let (head, total, used) = match flag {
                    "-P" => (BLOCKS, 1024, used),
                    _ => (INODES, 100, inodes),
                };
                let line = |n: u64, at| format!("tmpfs {total} {n} {} 0% {at}", total - n);
                Ok(row(
                    head,
                    &format!("{}\n{}", line(used[0], "/s"), line(used[1], "/m")),
                ))
            };
            attribute(Ok(dir), df, &mounts, 100, [output.as_bytes(), b""])
        };
        let bytes = Attribution::Exceeded(Cap::ScratchBytes);
        let files = Attribution::Exceeded(Cap::ScratchFiles);
        assert_eq!(judge([1016, 504], [98, 98], ""), Attribution::Clear);
        assert_eq!(judge([1020, 0], [1, 1], ""), bytes);
        assert_eq!(judge([0, 508], [1, 1], ""), bytes);
        assert_eq!(judge([0, 0], [99, 1], ""), files);
        assert_eq!(judge([0, 0], [1, 99], ""), files);
        assert!(matches!(
            judge([0, 0], [1, 1], "Error: ENOSPC: no space left on device, write"),
            Attribution::Unobservable(why) if why.contains("No space left on device")
        ));
        let no_df = |_: &str| Err("df broke".to_string());
        let failed = attribute(Ok(dir), no_df, &mounts, 100, [b"", b""]);
        assert!(matches!(failed, Attribution::Unobservable(why) if why.contains("df broke")));
        // Evidence in the cgroup needs no `df`; an unreadable cgroup is never "clear".
        write("pids.events", "max 1\n");
        let breach = attribute(Ok(dir), no_df, &mounts, 100, [b"", b""]);
        assert_eq!(breach, Attribution::Exceeded(Cap::Processes));
        write("memory.events", "oom_kill 1\n");
        let breach = attribute(Ok(dir), no_df, &mounts, 100, [b"", b""]);
        assert_eq!(breach, Attribution::Exceeded(Cap::Memory));
        let lost = attribute(Err("gone"), no_df, &mounts, 100, [b"", b""]);
        assert_eq!(lost, Attribution::Unobservable("gone".into()));
    }

    /// Where `/proc` hides the container's process, the cgroup advice would mislead.
    #[test]
    fn a_hidden_proc_is_named_when_the_cgroup_file_cannot_be_read() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("self")).unwrap();
        let why = |options: &str| {
            let line = format!("25 30 0:23 / /proc rw shared:12 - proc proc {options}\n");
            std::fs::write(tmp.path().join("self/mountinfo"), line).unwrap();
            cgroup_dir(tmp.path(), Path::new("/cg"), "7", "abc").unwrap_err()
        };
        let hidden = why("rw,hidepid=invisible");
        let fix = "(hidepid); mount /proc with a gid= option";
        assert!(
            hidden.contains(fix) && !hidden.contains("cgroup2fs"),
            "{hidden}"
        );
        let plain = why("rw");
        assert!(
            plain.contains("cgroup2fs") && !plain.contains("hidepid"),
            "{plain}"
        );
    }
}
