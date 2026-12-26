#![cfg(feature = "test-hooks")]

use blindhunk_repo::git::{AttrSource, Git, LogCommit, NumstatEntry};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Plain `git` for the setup, with nothing of the developer's environment.
fn git_in(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(name);
        }
    }
    cmd.current_dir(dir)
        .env("HOME", dir.join(".git/test-home"))
        .env("XDG_CONFIG_HOME", dir.join(".git/test-home/.config"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    cmd
}

/// Runs plain git, `input` on stdin, and returns its stdout without the last newline.
fn run(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = git_in(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

fn repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    run(tmp.path(), &["init", "-q", "-b", "main"], b"");
    tmp
}

fn write(dir: &Path, path: &str, bytes: &[u8]) {
    let path = dir.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// Commits everything with a committer date of `time` and returns the commit ID.
fn commit(dir: &Path, time: u64, subject: &str) -> String {
    run(dir, &["add", "-A"], b"");
    let out = git_in(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args([
            "commit",
            "-q",
            "--allow-empty",
            "--allow-empty-message",
            "-m",
            subject,
        ])
        .env("GIT_AUTHOR_DATE", format!("@{time} +0000"))
        .env("GIT_COMMITTER_DATE", format!("@{time} +0000"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    run(dir, &["rev-parse", "HEAD"], b"")
}

fn open(dir: &Path) -> Git {
    let git = Git::new(dir).unwrap();
    let top = git.toplevel().unwrap().unwrap();
    git.with_dir(top)
}

fn ids(log: &[LogCommit]) -> Vec<&str> {
    log.iter().map(|c| c.commit.as_str()).collect()
}

fn entry(path: &str, added: u32, deleted: u32) -> NumstatEntry {
    NumstatEntry {
        path: path.into(),
        old_path: None,
        added: Some(added),
        deleted: Some(deleted),
    }
}

/// `commits` first-parent commits, one line of `f.txt` changed in each.
fn linear(dir: &Path, commits: usize) {
    let mut stream = Vec::new();
    for i in 1..=commits {
        let body = format!("line {i}\n");
        write!(
            stream,
            "commit refs/heads/main\ncommitter t <t@t> {} +0000\ndata <<M\nc{i}\nM\n\
             M 644 inline f.txt\ndata {}\n{body}",
            1_000_000_000 + i,
            body.len(),
        )
        .unwrap();
    }
    run(dir, &["fast-import", "--quiet"], &stream);
    run(dir, &["reset", "-q", "--hard", "main"], b"");
}

#[test]
fn log_numstat_two_passes_over_same_first_parent_range() {
    let tmp = repo();
    let dir = tmp.path();
    linear(dir, 200);
    // A side branch: its commit is not on the first-parent line, its merge is.
    run(dir, &["checkout", "-q", "-b", "side"], b"");
    write(dir, "side.txt", b"s\n");
    let side = commit(dir, 1_100_000_000, "side");
    run(dir, &["checkout", "-q", "main"], b"");
    run(dir, &["merge", "-q", "--no-ff", "--no-commit", "side"], b"");
    let merge = commit(dir, 1_100_000_001, "merge side");
    write(dir, "f.txt", b"line   200  \n\n\n");
    let ws = commit(dir, 1_100_000_002, "whitespace only");

    let git = open(dir);
    for max in [200_u32, 201] {
        let (raw, trimmed) = (
            git.log_numstat(&ws, max, false).unwrap(),
            git.log_numstat(&ws, max, true).unwrap(),
        );
        let want = run(
            dir,
            &[
                "rev-list",
                "--first-parent",
                &format!("--max-count={max}"),
                &ws,
            ],
            b"",
        );
        let want: Vec<&str> = want.lines().collect();
        assert_eq!(want.len(), max as usize);
        assert_eq!(ids(&raw), want, "max {max}");
        assert_eq!(ids(&trimmed), want, "max {max}");
        assert!(!ids(&raw).contains(&side.as_str()));
        assert_eq!(raw[0].subject, b"whitespace only");
        assert_eq!(raw[0].time, 1_100_000_002);
        assert_eq!(raw[0].files, [entry("f.txt", 3, 1)]);
        assert!(
            trimmed[0]
                .files
                .iter()
                .all(|f| (f.added, f.deleted) == (Some(0), Some(0))),
            "{:?}",
            trimmed[0].files
        );
        // A merge counts against its first parent only.
        assert_eq!(raw[1].commit, merge);
        assert_eq!(raw[1].files, [entry("side.txt", 1, 0)]);
        assert_eq!(trimmed[1], raw[1]);
    }
    // The window ends inside the output of a whitespace-only commit.
    assert_eq!(git.log_numstat(&ws, 1, true).unwrap().len(), 1);
}

#[test]
fn log_marks_binary_entries_and_renames() {
    let tmp = repo();
    let dir = tmp.path();
    let text = b"a\nb\nc\nd\ne\nf\n";
    write(dir, "old.txt", text);
    write(dir, "bin", b"\0\x01");
    write(dir, "sub/img", b"\0\x02\x03");
    commit(dir, 1_000_000_000, "one");
    std::fs::create_dir(dir.join("new dir")).unwrap();
    std::fs::rename(dir.join("old.txt"), dir.join("new dir/new.txt")).unwrap();
    std::fs::rename(dir.join("sub/img"), dir.join("sub/img2")).unwrap();
    write(dir, "bin", b"\0\x04");
    // Names that look like the framing of the output.
    let odd: &[u8] = b"\x01tab\there\nnew line \xff";
    std::fs::write(dir.join(std::ffi::OsStr::from_bytes(odd)), "x\n").unwrap();
    commit(dir, 1_000_000_001, "fix: two\nlines\n\nbody");
    let empty = commit(dir, 1_000_000_002, "");
    let head = commit(dir, 1_000_000_003, "-\t-\t\u{1}tail");

    let git = open(dir);
    for ignore_ws in [false, true] {
        let log = git.log_numstat(&head, 10, ignore_ws).unwrap();
        assert_eq!(log.len(), 4);
        assert_eq!(log[0].subject, b"-\t-\t\x01tail");
        assert_eq!(
            (log[1].commit.as_str(), log[1].subject.as_slice()),
            (empty.as_str(), &b""[..])
        );
        assert!(log[1].files.is_empty(), "{:?}", log[1].files);
        assert_eq!(log[2].subject, b"fix: two lines");
        let find = |path: &[u8]| {
            log[2]
                .files
                .iter()
                .find(|f| f.path == path)
                .unwrap_or_else(|| panic!("{path:?}: {:?}", log[2].files))
        };
        let bin = find(b"bin");
        assert_eq!((bin.added, bin.deleted, &bin.old_path), (None, None, &None));
        let moved = find(b"new dir/new.txt");
        assert_eq!(moved.old_path.as_deref(), Some(&b"old.txt"[..]));
        assert_eq!((moved.added, moved.deleted), (Some(0), Some(0)));
        let image = find(b"sub/img2");
        assert_eq!(image.old_path.as_deref(), Some(&b"sub/img"[..]));
        assert_eq!((image.added, image.deleted), (None, None));
        assert_eq!((find(odd).added, find(odd).deleted), (Some(1), Some(0)));
        assert_eq!(log[2].files.len(), 4);
        assert_eq!(log[3].files.len(), 3);
    }
}

/// Stores a commit object written by hand on top of HEAD.
fn raw_commit(dir: &Path, committer: &str, rest: &str) -> String {
    let tree = run(dir, &["rev-parse", "HEAD^{tree}"], b"");
    let parent = run(dir, &["rev-parse", "HEAD"], b"");
    let object = format!(
        "tree {tree}\nparent {parent}\nauthor t <t@t> 1000000000 +0000\n{committer}\n{rest}"
    );
    run(
        dir,
        &[
            "hash-object",
            "-t",
            "commit",
            "-w",
            "--stdin",
            "--literally",
        ],
        object.as_bytes(),
    )
}

fn sorted_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Both passes in a process of its own, whose every spawn is logged; returns what they read, one
/// pass a line, and the spawn log.
fn logged(dir: &Path, head: &str, scratch: &Path) -> (String, String) {
    let (spawns, out) = (scratch.join("spawns"), scratch.join("out"));
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "log_helper", "--ignored"])
        .env("BH_LOG_REPO", dir)
        .env("BH_LOG_HEAD", head)
        .env("BH_LOG_OUT", &out)
        .env("BLINDHUNK_TEST_SPAWN_LOG", &spawns)
        .env("HOME", scratch)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    (
        std::fs::read_to_string(out).unwrap(),
        std::fs::read_to_string(spawns).unwrap(),
    )
}

#[test]
#[ignore = "re-executed by the spawn log tests"]
fn log_helper() {
    let (Some(dir), Ok(head), Some(out)) = (
        std::env::var_os("BH_LOG_REPO"),
        std::env::var("BH_LOG_HEAD"),
        std::env::var_os("BH_LOG_OUT"),
    ) else {
        return;
    };
    let git = open(Path::new(&dir));
    let passes = [false, true].map(|ws| git.log_numstat(&head, 100, ws).unwrap());
    std::fs::write(out, format!("{:?}\n{:?}", passes[0], passes[1])).unwrap();
}

#[test]
fn log_runs_no_signature_textconv_or_external_diff() {
    let tmp = repo();
    let dir = tmp.path();
    let tools = tempfile::tempdir().unwrap();
    let sentinel = tools.path().join("sentinel");
    std::fs::create_dir(&sentinel).unwrap();
    let script = |name: &str| -> PathBuf {
        let path = tools.path().join(name);
        let draft = tools.path().join(format!("{name}.draft"));
        let body = format!("#!/bin/sh\n: > {}/{name}\n", sentinel.display());
        std::fs::write(&draft, body).unwrap();
        std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o755)).unwrap();
        // `cp` writes the file that runs: a write descriptor held here would be inherited by
        // another test's fork and make the script "Text file busy".
        let copied = Command::new("cp")
            .arg("-p")
            .args([&draft, &path])
            .env("HOME", tools.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status();
        assert!(copied.unwrap().success());
        path
    };
    write(dir, "a.txt", b"one\n");
    write(dir, ".gitattributes", b"*.txt diff=hostile\n");
    let root = commit(dir, 1_000_000_000, "root");
    write(dir, "a.txt", b"two\n");
    commit(dir, 1_000_000_001, "change");
    // A commit that claims to be signed, so that a signature check has something to run on.
    let signed = raw_commit(
        dir,
        "committer t <t@t> 1000000002 +0000",
        "gpgsig -----BEGIN PGP SIGNATURE-----\n \n x\n -----END PGP SIGNATURE-----\n\nsigned\n",
    );
    run(dir, &["update-ref", "HEAD", &signed], b"");
    for (key, value) in [
        ("log.showSignature", "true".into()),
        ("gpg.program", script("gpg")),
        ("diff.external", script("external")),
        ("diff.hostile.textconv", script("textconv")),
        ("diff.hostile.command", script("driver")),
        ("core.pager", script("pager")),
        ("core.fsmonitor", script("fsmonitor")),
        ("mailmap.file", tools.path().join("mailmap")),
    ] {
        run(dir, &["config", key, value.to_str().unwrap()], b"");
    }
    // The control: plain git does run what the config names.
    let _ = git_in(dir)
        .args(["log", "-p", "--ext-diff", "--max-count=2"])
        .output()
        .unwrap();
    let _ = git_in(dir)
        .args([
            "log",
            "-p",
            "--textconv",
            "--no-ext-diff",
            "--max-count=2",
            "HEAD^",
        ])
        .output()
        .unwrap();
    let ran = sorted_names(&sentinel);
    for name in ["driver", "gpg"] {
        assert!(ran.contains(&name.to_owned()), "control: {ran:?}");
    }
    for name in ran {
        std::fs::remove_file(sentinel.join(name)).unwrap();
    }
    // These run nothing, but would change what is read.
    for (key, value) in [
        ("diff.orderFile", "/nonexistent/order"),
        ("i18n.logOutputEncoding", "UTF-16"),
        ("log.showRoot", "false"),
        ("diff.relative", "true"),
        ("core.bigFileThreshold", "1"),
        ("diff.ignoreSubmodules", "all"),
    ] {
        run(dir, &["config", key, value], b"");
    }

    let scratch = tempfile::tempdir().unwrap();
    let (read, spawns) = logged(dir, &signed, scratch.path());
    assert_eq!(sorted_names(&sentinel), Vec::<String>::new(), "{spawns}");
    assert!(
        spawns.lines().all(|l| l.starts_with("tool:git ")),
        "{spawns}"
    );
    let git = open(dir);
    let log = git.log_numstat(&signed, 10, false).unwrap();
    assert_eq!(read.lines().next(), Some(format!("{log:?}").as_str()));
    assert_eq!(log.len(), 3);
    assert_eq!(log[0].subject, b"signed");
    assert_eq!(log[1].files, [entry("a.txt", 1, 1)]);
    assert_eq!(log[2].commit, root);
    assert_eq!(
        log[2].files,
        [entry(".gitattributes", 1, 0), entry("a.txt", 1, 0)]
    );
    // From below the top, `diff.relative` would hide every other file.
    write(dir, "sub/kept", b"");
    let below = Git::new(&dir.join("sub")).unwrap();
    assert_eq!(below.log_numstat(&signed, 10, false).unwrap(), log);

    // A submodule bump is listed whatever the configuration and `.gitmodules` say of it.
    write(
        dir,
        ".gitmodules",
        b"[submodule \"sub\"]\n\tpath = module\n\turl = ./sub\n\tignore = all\n",
    );
    let bump = |parent: &str, linked: &str| {
        let gitlink = format!("160000,{linked},module");
        run(
            dir,
            &["update-index", "--add", "--cacheinfo", &gitlink],
            b"",
        );
        let tree = run(dir, &["write-tree"], b"");
        run(
            dir,
            &["commit-tree", &tree, "-p", parent, "-m", "bump"],
            b"",
        )
    };
    let added = bump(&signed, &root);
    let bumped = bump(&added, &signed);
    assert_eq!(
        git.log_numstat(&bumped, 1, false).unwrap()[0].files,
        [entry("module", 1, 1)]
    );

    // A committer line that gives no date does not end the history.
    let undated = raw_commit(dir, "committer broken", "\nundated\n");
    let log = git.log_numstat(&undated, 1, false).unwrap();
    assert_eq!(
        (log[0].time, log[0].subject.as_slice()),
        (0, &b"undated"[..])
    );
}

#[test]
fn log_respects_max_count() {
    let tmp = repo();
    let dir = tmp.path();
    linear(dir, 5);
    let head = run(dir, &["rev-parse", "HEAD"], b"");
    let git = open(dir);
    for (max, want) in [(0, 0), (1, 1), (3, 3), (5, 5), (5000, 5)] {
        let log = git.log_numstat(&head, max, false).unwrap();
        assert_eq!(log.len(), want, "max {max}");
    }
    let subjects: Vec<Vec<u8>> = git
        .log_numstat(&head, 3, false)
        .unwrap()
        .into_iter()
        .map(|c| c.subject)
        .collect();
    assert_eq!(subjects, [b"c5", b"c4", b"c3"]);
    // A revision is never read as an option or as a path of the work tree.
    write(dir, "HEAD", b"");
    assert_eq!(git.log_numstat("HEAD", 1, false).unwrap()[0].commit, head);
    assert!(git.log_numstat("--all", 1, false).is_err());
}

#[test]
fn log_logs_tool_git_only() {
    let tmp = repo();
    let dir = tmp.path();
    linear(dir, 3);
    let head = run(dir, &["rev-parse", "HEAD"], b"");
    let scratch = tempfile::tempdir().unwrap();
    let (_, spawns) = logged(dir, &head, scratch.path());
    assert!(
        spawns.lines().all(|l| l.starts_with("tool:git ")),
        "{spawns}"
    );
    let logs: Vec<&str> = spawns.lines().filter(|l| l.contains(" log ")).collect();
    assert_eq!(logs.len(), 2, "{spawns}");
    for line in &logs {
        // The hardened prefix, then the reader's own options, the revision after the marker.
        assert!(
            line.contains(" --no-pager -c core.fsmonitor=false -c protocol.allow=never "),
            "{line}"
        );
        assert!(line.contains(" -c core.hooksPath="), "{line}");
        let tail = line.split_once(" -c log.showSignature=false ").unwrap().1;
        let ws = if line == &logs[1] {
            "-w --ignore-blank-lines "
        } else {
            ""
        };
        assert_eq!(
            tail,
            format!(
                "-c diff.orderFile=/dev/null -c i18n.logOutputEncoding=UTF-8 \
                 -c log.showRoot=true -c diff.relative=false \
                 -c core.bigFileThreshold=512m log --first-parent \
                 --diff-merges=first-parent --numstat -M --no-textconv --no-ext-diff --no-color \
                 --no-show-signature --no-notes --no-mailmap --ignore-submodules=none -z \
                 --format=%x01%H%x00%ct%x00%s \
                 --max-count=100 {ws}--end-of-options {head} --"
            )
        );
    }
}

#[test]
fn check_attr_reads_each_listed_attribute() {
    let tmp = repo();
    let dir = tmp.path();
    write(
        dir,
        ".gitattributes",
        b"vendor2/** linguist-vendored\ngen/** linguist-generated\n\
          both linguist-vendored=true linguist-generated\nno -linguist-vendored linguist-generated=false\n",
    );
    let head = commit(dir, 1_000_000_000, "attributes");
    let paths: Vec<Vec<u8>> = ["vendor2/a.py", "gen/b.py", "src/c.py", "both", "no"]
        .map(|p| p.as_bytes().to_vec())
        .into();
    let both = ["linguist-vendored", "linguist-generated"];
    let git = open(dir);
    for source in [
        AttrSource::Worktree,
        AttrSource::Index,
        AttrSource::Tree(&head),
    ] {
        assert_eq!(
            git.check_attr(source, &paths, &both).unwrap(),
            [
                [true, false],
                [false, true],
                [false, false],
                [true, true],
                [false, false]
            ],
            "{source:?}"
        );
    }
    assert_eq!(
        git.check_attr(AttrSource::Worktree, &paths, &["linguist-generated"])
            .unwrap(),
        [[false], [true], [false], [true], [false]]
    );
    assert_eq!(
        git.check_attr(AttrSource::Worktree, &paths, &[]).unwrap(),
        vec![Vec::<bool>::new(); 5]
    );
    assert!(
        git.check_attr(AttrSource::Worktree, &[], &both)
            .unwrap()
            .is_empty()
    );
}

/// Stores a tree written by hand: names that git's own commands do not write.
fn raw_tree(dir: &Path, entries: &[(&str, &str)]) -> String {
    let mut object = Vec::new();
    for (name, oid) in entries {
        write!(object, "100644 {name}\0").unwrap();
        object.extend(
            (0..oid.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&oid[i..i + 2], 16).unwrap()),
        );
    }
    run(
        dir,
        &["hash-object", "-t", "tree", "-w", "--stdin", "--literally"],
        &object,
    )
}

#[test]
fn log_returns_the_unsafe_paths_of_an_old_commit_as_they_are() {
    let tmp = repo();
    let dir = tmp.path();
    let blob = |bytes: &[u8]| run(dir, &["hash-object", "-w", "--stdin"], bytes);
    let (dots, absolute, inner, kept, plain) = (
        blob(b"one\n"),
        blob(b"two\nlines\nthat\nmove\n"),
        blob(b"three\n"),
        blob(b"kept\n"),
        blob(b"plain\nname\nthat\nleaves\n"),
    );
    // In tree order.
    let old = raw_tree(
        dir,
        &[
            ("..", &dots),
            ("/abs", &absolute),
            ("a/../b", &inner),
            ("ok", &kept),
            ("plain", &plain),
        ],
    );
    let old = run(dir, &["commit-tree", &old, "-m", "old"], b"");
    let clean = raw_tree(
        dir,
        &[("../new", &plain), ("moved", &absolute), ("ok", &kept)],
    );
    let head = run(dir, &["commit-tree", &clean, "-p", &old, "-m", "head"], b"");

    let git = open(dir);
    for ignore_ws in [false, true] {
        let log = git.log_numstat(&head, 10, ignore_ws).unwrap();
        assert_eq!(ids(&log), [head.as_str(), old.as_str()]);
        let moved = NumstatEntry {
            old_path: Some(b"/abs".to_vec()),
            ..entry("moved", 0, 0)
        };
        let left = NumstatEntry {
            old_path: Some(b"plain".to_vec()),
            ..entry("../new", 0, 0)
        };
        assert_eq!(
            log[0].files,
            [entry("..", 0, 1), left, entry("a/../b", 0, 1), moved]
        );
        assert_eq!(
            log[1].files,
            [
                entry("..", 1, 0),
                entry("/abs", 4, 0),
                entry("a/../b", 1, 0),
                entry("ok", 1, 0),
                entry("plain", 4, 0),
            ]
        );
    }
}
