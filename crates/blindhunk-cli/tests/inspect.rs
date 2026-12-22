#![cfg(feature = "test-hooks")]
#![cfg(unix)]
//! AC-001 / PROH-005: `snapshot` on an armed repository runs no project code. The spawn log, which
//! every spawn path writes under `test-hooks`, holds only hardened `tool:git` lines.

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr::null_mut;

use serde_json::Value;
use support::{BIN, ConfigRepo, GitRepo, armed_config_repo, run_blindhunk_env, tree_manifest};

const TRAPS: [&str; 12] = [
    "build.rs",
    "clean",
    "external",
    "fsmonitor",
    "pager",
    "post-checkout",
    "post-index-change",
    "postinstall",
    "pre-commit",
    "setup.py",
    "smudge",
    "textconv",
];

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// `armed_config_repo` plus a pager and the npm, Python and Cargo triggers, staged so the diff
/// selections list them.
fn armed() -> ConfigRepo {
    let c = armed_config_repo();
    let r = &c.repo;
    let m = c.markers.display();
    let pager = r.tmp.path().join("pager.sh");
    script(&pager, &format!("touch {m}/pager; cat >/dev/null"));
    r.git(&["config", "core.pager", pager.to_str().unwrap()]);
    r.write(
        "package.json",
        &format!(
            r#"{{"name":"trap","version":"1.0.0","scripts":{{"postinstall":"touch {m}/postinstall"}}}}"#
        ),
    );
    r.write("setup.py", &format!("open('{m}/setup.py', 'w').close()\n"));
    r.write(
        "Cargo.toml",
        "[package]\nname = \"trap\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"trap.rs\"\n[workspace]\n",
    );
    r.write("trap.rs", "");
    r.write(
        "build.rs",
        &format!("fn main() {{ std::fs::write(\"{m}/build.rs\", \"\").unwrap(); }}\n"),
    );
    r.git(&[
        "add",
        "package.json",
        "setup.py",
        "Cargo.toml",
        "trap.rs",
        "build.rs",
    ]);
    c.clear_markers();
    c
}

/// A pseudo-terminal (master, slave): git pages only when stdout is one.
fn pty() -> (OwnedFd, OwnedFd) {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: `openpty` fills both descriptors (null arguments mean defaults); each is owned once.
    unsafe {
        let rc = libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut());
        assert_eq!(rc, 0, "openpty");
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    }
}

/// Runs a tool on the twin the careless way, honouring the project's config, and returns the
/// traps it sprang.
fn sprung(c: &ConfigRepo, home: &Path, mut cmd: Command) -> BTreeSet<String> {
    c.clear_markers();
    cmd.current_dir(&c.repo.dir)
        .env("HOME", home)
        .env_remove("GIT_PAGER")
        .env_remove("PAGER")
        .stdin(Stdio::null());
    let out = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(out.status.success(), "{cmd:?}: {out:?}");
    c.marker_names().into_iter().collect()
}

fn control_fires_every_trap() {
    let twin = armed();
    let home = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let mut cmd = twin.repo.command();
        cmd.args(args);
        sprung(&twin, home.path(), cmd)
    };
    let mut fired = git(&["diff"]);
    assert!(
        fired.contains("clean"),
        "the fixture is not armed: {fired:?}"
    );
    fired.extend(git(&["diff", "--no-ext-diff"]));
    fired.extend(git(&["checkout", "--", "src/lib.rs"]));
    fired.extend(git(&["commit", "-qam", "control"]));

    let (_master, slave) = pty();
    let mut paged = twin.repo.command();
    paged.args(["log", "-1"]).stdout(Stdio::from(slave));
    fired.extend(sprung(&twin, home.path(), paged));

    let mut python = Command::new("python3");
    python.arg("setup.py");
    fired.extend(sprung(&twin, home.path(), python));
    let mut npm = Command::new("npm");
    npm.args([
        "install",
        "--offline",
        "--no-audit",
        "--no-fund",
        "--no-update-notifier",
    ]);
    fired.extend(sprung(&twin, home.path(), npm));
    let mut cargo = Command::new(env!("CARGO"));
    cargo
        .args(["check", "--offline", "--quiet"])
        .env("CARGO_HOME", home.path().join("cargo"))
        .env("CARGO_TARGET_DIR", home.path().join("target"))
        .env("RUSTC", Path::new(env!("CARGO")).with_file_name("rustc"))
        .env_remove("RUSTC_WRAPPER");
    fired.extend(sprung(&twin, home.path(), cargo));

    assert_eq!(fired.iter().collect::<Vec<_>>(), TRAPS);
}

fn log_lines(log: &Path) -> Vec<String> {
    let text = fs::read_to_string(log).unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

#[test]
fn inspect_snapshot_runs_no_project_code() {
    control_fires_every_trap();

    let c = armed();
    let scratch = tempfile::tempdir().unwrap();
    let log = scratch.path().join("spawn.log");
    let home = scratch.path().join("home");
    let before = tree_manifest(&c.repo.dir);
    for selection in [&[][..], &["--staged"], &["--base", "HEAD~1"]] {
        let args = [&["snapshot", "--format", "json"][..], selection].concat();
        let env = [
            ("HOME", scratch.path()),
            ("BLINDHUNK_HOME", home.as_path()),
            ("BLINDHUNK_TEST_SPAWN_LOG", log.as_path()),
        ];
        let out = run_blindhunk_env(&args, &c.repo.dir, &env);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
        let record: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(
            !record["entries"].as_array().unwrap().is_empty(),
            "{args:?} listed nothing"
        );
        assert_eq!(c.marker_names(), Vec::<String>::new(), "{args:?}");
        assert_eq!(
            tree_manifest(&c.repo.dir),
            before,
            "{args:?} changed the worktree or .git"
        );
    }

    let lines = log_lines(&log);
    // So 0 `project` and 0 `tool:docker` lines.
    assert!(
        lines.iter().all(|l| l.starts_with("tool:git ")),
        "{lines:#?}"
    );
    let (probes, runs): (Vec<_>, Vec<_>) = lines.iter().partition(|l| l.ends_with(" --version"));
    assert!(!probes.is_empty(), "the version probe is not logged");
    assert!(
        runs.iter().any(|l| l.ends_with(" cat-file --batch")),
        "the streaming read is not logged: {runs:#?}"
    );
    for line in runs {
        assert!(line.contains("core.fsmonitor=false"), "{line}");
        let (_, rest) = line.split_once("core.hooksPath=").expect(line);
        let hooks = Path::new(rest.split(" -c ").next().unwrap());
        assert!(
            hooks.is_absolute() && !hooks.starts_with(&c.repo.dir),
            "hooks resolve inside the repository: {line}"
        );
    }
}

#[test]
fn an_unloggable_spawn_fails_the_run() {
    let c = armed();
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("home");
    // A directory cannot be opened for appending.
    let env = [
        ("HOME", scratch.path()),
        ("BLINDHUNK_HOME", home.as_path()),
        ("BLINDHUNK_TEST_SPAWN_LOG", scratch.path()),
    ];
    let out = run_blindhunk_env(&["snapshot", "--format", "json"], &c.repo.dir, &env);
    assert_eq!(out.status.code(), Some(101), "{out:?}");
}

#[test]
fn fixture_ignores_an_inherited_git_environment() {
    const NAME: &str = "fixture_ignores_an_inherited_git_environment";
    // The child run: only build the fixture, under the environment the parent set.
    if std::env::var_os("BH_TEST_BUILD_FIXTURE").is_some() {
        armed();
        return;
    }
    let victim = GitRepo::new();
    victim.write("a.txt", "a\n");
    victim.commit_all("victim");
    let before = tree_manifest(&victim.dir);
    let git_dir = victim.path(".git");
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", NAME])
        .env("BH_TEST_BUILD_FIXTURE", "1")
        .env("GIT_DIR", &git_dir)
        .env("GIT_INDEX_FILE", git_dir.join("index"))
        .env("GIT_CONFIG", git_dir.join("config"))
        .output()
        .unwrap();
    assert_eq!(tree_manifest(&victim.dir), before, "the victim changed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{out:?}"
    );
}

#[test]
fn spawn_log_control_counts_project_spawns() {
    let scratch = tempfile::tempdir().unwrap();
    let log = scratch.path().join("spawn.log");
    let home = scratch.path().join("home");
    let fake = scratch.path().join("python");
    script(&fake, "exit 5");
    // Not `run_blindhunk_env`: it reads only after exit, and this report overflows the pipe.
    let out = Command::new(BIN)
        .args(["demo", "--runtime", "python", "--json"])
        .current_dir(scratch.path())
        .env("HOME", scratch.path())
        .env("BLINDHUNK_HOME", home)
        .env("BLINDHUNK_PYTHON", &fake)
        .env("BLINDHUNK_TEST_SPAWN_LOG", &log)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let lines = log_lines(&log);
    let project = format!("project {} ", fake.display());
    assert!(lines.iter().any(|l| l.starts_with(&project)), "{lines:#?}");
}

/// The only non-test sources that may start a process.
const AUDITED: [&str; 3] = [
    "blindhunk-repo/src/git.rs",
    "blindhunk-runner/src/local.rs",
    "blindhunk-runner/src/oci.rs",
];

/// Rust source as `(line, token)`: identifiers, `::` and single punctuation. Comments are dropped
/// and literals become `""`, so neither can hide a name, fake a test module or unbalance a brace.
fn tokens(source: &str) -> Vec<(usize, String)> {
    let s: Vec<char> = source.chars().collect();
    let at = |i: usize| s.get(i).copied().unwrap_or('\0');
    let word_char = |c: char| c.is_alphanumeric() || c == '_';
    let (mut out, mut i, mut line, mut seen) = (Vec::new(), 0, 1, 0);
    while i < s.len() {
        line += s[seen..i].iter().filter(|&&c| c == '\n').count();
        seen = i;
        let start = i;
        let token = match s[i] {
            '/' if at(i + 1) == '/' => {
                while i < s.len() && s[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '/' if at(i + 1) == '*' => {
                let mut depth = 0;
                while i < s.len() {
                    let step = match (s[i], at(i + 1)) {
                        ('/', '*') => 1,
                        ('*', '/') => -1,
                        _ => 0,
                    };
                    depth += step;
                    i += if step == 0 { 1 } else { 2 };
                    if depth == 0 {
                        break;
                    }
                }
                continue;
            }
            '"' => {
                i += 1;
                while i < s.len() && s[i] != '"' {
                    i += if s[i] == '\\' { 2 } else { 1 };
                }
                i += 1;
                "\"\"".to_owned()
            }
            '\'' if at(i + 1) == '\\' => {
                i += 3;
                while i < s.len() && s[i] != '\'' {
                    i += 1;
                }
                i += 1;
                "\"\"".to_owned()
            }
            '\'' if at(i + 2) == '\'' => {
                i += 3;
                "\"\"".to_owned()
            }
            // A lifetime: the quote alone is dropped.
            '\'' => {
                i += 1;
                continue;
            }
            c if word_char(c) => {
                while word_char(at(i)) {
                    i += 1;
                }
                let word: String = s[start..i].iter().collect();
                let hashes = (i..s.len()).take_while(|&j| s[j] == '#').count();
                if !matches!(word.as_str(), "r" | "br" | "cr") {
                    word
                } else if at(i + hashes) == '"' {
                    i += hashes + 1;
                    while i < s.len() && !(s[i] == '"' && (1..=hashes).all(|k| at(i + k) == '#')) {
                        i += 1;
                    }
                    i += hashes + 1;
                    "\"\"".to_owned()
                } else if hashes == 1 {
                    // A raw identifier: `r#name` is `name`.
                    i += 1;
                    continue;
                } else {
                    word
                }
            }
            ':' if at(i + 1) == ':' => {
                i += 2;
                "::".to_owned()
            }
            c => {
                i += 1;
                if c.is_whitespace() {
                    continue;
                }
                c.to_string()
            }
        };
        out.push((line, token));
    }
    out
}

/// `tokens` without the brace-matched bodies of test-only modules. Everything else, code after a
/// test module included, is product code.
fn product(all: Vec<(usize, String)>) -> Vec<(usize, String)> {
    let shapes: [&[&str]; 3] = [
        &["#", "[", "cfg", "(", "test", ")", "]", "mod"],
        &[
            "#", "[", "cfg", "(", "test", ")", "]", "pub", "(", "crate", ")", "mod",
        ],
        &[
            "#", "[", "cfg", "(", "all", "(", "test", ",", "unix", ")", ")", "]", "mod",
        ],
    ];
    let (mut out, mut i) = (Vec::new(), 0);
    while i < all.len() {
        let rest = &all[i..];
        let body = shapes.iter().find_map(|shape| {
            let open = shape.len() + 1;
            (rest.get(open)?.1 == "{" && rest.iter().map(|t| &t.1).zip(*shape).all(|(a, b)| a == b))
                .then_some(open)
        });
        let Some(open) = body else {
            out.push(all[i].clone());
            i += 1;
            continue;
        };
        let mut depth = 0;
        i += open;
        while i < all.len() {
            match all[i].1.as_str() {
                "{" => depth += 1,
                "}" => depth -= 1,
                _ => {}
            }
            i += 1;
            if depth == 0 {
                break;
            }
        }
    }
    out
}

/// `line: token` for everything in product code that starts a process, could name the means to,
/// or compiles source from where this scan does not look.
// Known limits: UFCS (`Command::output(&mut c)`), `cfg_attr(.., path = ..)`, macro-built names, `build.rs` output, a dependency that spawns.
fn spawn_sites(source: &str) -> Vec<String> {
    // What may be named under a `process` module; anything else there is a way to `Command`.
    const HARMLESS: [&str; 6] = [
        "ExitCode",
        "ExitStatus",
        "ExitStatusExt",
        "abort",
        "exit",
        "id",
    ];
    const BANNED: [&str; 24] = [
        "CommandExt",
        "SYS_clone",
        "SYS_clone3",
        "SYS_execve",
        "SYS_execveat",
        "SYS_fork",
        "SYS_vfork",
        "asm",
        "execl",
        "execle",
        "execlp",
        "execv",
        "execve",
        "execveat",
        "execvp",
        "execvpe",
        "fexecve",
        "fork",
        "forkpty",
        "popen",
        "posix_spawn",
        "posix_spawnp",
        "system",
        "vfork",
    ];
    let code = product(tokens(source));
    let word = |i: usize| code.get(i).map_or("", |t| t.1.as_str());
    let before = |i: usize, n: usize| i.checked_sub(n).map_or("", word);
    (0..code.len())
        .filter(|&i| match word(i) {
            "Command" => word(i + 1) == "as" || (word(i + 1) == "::" && word(i + 2) == "new"),
            "process" => match word(i + 1) {
                "::" if word(i + 2) == "{" => (i + 3..code.len())
                    .map(word)
                    .take_while(|w| *w != "}")
                    .any(|w| w != "," && !HARMLESS.contains(&w)),
                "::" => !HARMLESS.contains(&word(i + 2)),
                "as" => true,
                // The module itself imported, to be reached under its short name.
                ";" | "," | "}" => matches!(before(i, 1), "::" | "{" | ","),
                _ => false,
            },
            // The syscalls used elsewhere rename or open a file, or find and signal a process; none
            // starts one. Any other number counts.
            "syscall" => ![
                "SYS_renameat2",
                "SYS_openat2",
                "SYS_pidfd_open",
                "SYS_pidfd_send_signal",
            ]
            .iter()
            .any(|call| {
                (i + 1..)
                    .map(word)
                    .take(5)
                    .eq(["(", "libc", "::", call, ","])
            }),
            "spawn" | "output" | "status" => {
                before(i, 1) == "." && word(i + 1) == "(" && word(i + 2) == ")"
            }
            "include" => word(i + 1) == "!",
            "path" => before(i, 1) == "[" && before(i, 2) == "#" && word(i + 1) == "=",
            "clone" => before(i, 1) == "::" && before(i, 2) == "libc",
            w => BANNED.contains(&w),
        })
        .map(|i| format!("{}: {}", code[i].0, word(i)))
        .collect()
}

/// The one source a product file may pull in: the table of fixture bytes `build.rs` writes.
const INCLUDED: (&str, &str) = (
    "blindhunk-cli/src/fixture.rs",
    r#"include!(concat!(env!("OUT_DIR"), "/embedded.rs"));"#,
);

/// Every `.rs` file of a crate except its integration tests and build output.
fn sources(dir: &Path, top: bool, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if !(top && (path.ends_with("tests") || path.ends_with("target"))) {
                sources(&path, false, out);
            }
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn spawn_sites_are_audited() {
    let missed: Vec<&str> = [
        r#"fn f() { std::process::Command::new("x"); }"#,
        "use std::process::Command as C;",
        "use std::process::{self, Stdio};",
        "use std::{fs, process as p};",
        "use std::{process, fs};",
        "use std::process::*;",
        "use std::process;",
        "type C = std::process::Command;",
        "fn f(mut c: C) { c\n    .spawn(); }",
        "fn f() { unsafe { libc::fork() }; }",
        "use libc::execve as run;",
        "fn f() { unsafe { libc::posix_spawnp(a) }; }",
        "fn f() { unsafe { libc::syscall(libc::SYS_execve) }; }",
        "fn f() { unsafe { libc::clone(a) }; }",
        "#[cfg(test)]\nmod tests {}\nfn f() { Command::new(a); }",
        "// #[cfg(test)] mod tests {\nfn f() { Command::new(a); }",
        r##"const S: &str = r#"#[cfg(test)] mod tests {"#; fn f() { Command::new(a); }"##,
        "#[cfg(any(test, unix))]\nmod tests { fn f() { Command::new(a); } }",
        "#[cfg(test)]\nuse a;\nmod m { fn f() { Command::new(a); } }",
        "fn f(c: &mut C) { c.output(); }",
        "fn f(c: &mut C) { c.status(); }",
        r#"include!("spawns.rs");"#,
        r#"#[path = "spawns.rs"] mod m;"#,
        "fn f() { unsafe { libc::syscall(libc::SYS_renameat2 - 257, a) }; }",
        "fn f() { unsafe { libc::syscall(libc::SYS_openat2x, a) }; }",
        "fn f() { unsafe { libc::syscall(libc::SYS_execve, a) }; }",
    ]
    .into_iter()
    .filter(|source| spawn_sites(source).is_empty())
    .collect();
    assert_eq!(missed, Vec::<&str>::new(), "missed");
    for harmless in [
        r#"#[cfg(test)] mod tests { fn f() { let _ = ('{', "}"); Command::new("x"); } }"#,
        "#[cfg(all(test, unix))]\nmod tests { fn f() { Command::new(a); } }",
        "#[cfg(test)]\npub(crate) mod tests { fn f() { Command::new(a); } }",
        "// Command::new\nuse std::process::{ExitCode, exit};\nfn f<'a>(s: &'a S) { s.spawn(|| \"fork\"); std::process::id(); }",
        "fn f() { unsafe { libc::syscall(libc::SYS_renameat2, a) }; }",
        "fn f() { unsafe { libc::syscall(libc::SYS_openat2, a) }; }",
        "fn f() { unsafe { libc::syscall(libc::SYS_pidfd_open, a) }; }",
        "fn f() { unsafe { libc::syscall(libc::SYS_pidfd_send_signal, a) }; }",
    ] {
        assert_eq!(spawn_sites(harmless), Vec::<String>::new(), "{harmless}");
    }

    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in fs::read_dir(crates).unwrap() {
        sources(&entry.unwrap().path(), true, &mut files);
    }
    let mut spawning = BTreeSet::new();
    let mut unaudited = Vec::new();
    for file in &files {
        let name = file.strip_prefix(crates).unwrap().to_str().unwrap();
        let source = fs::read_to_string(file).unwrap();
        let mut sites = spawn_sites(&source);
        if name == INCLUDED.0
            && source.contains(INCLUDED.1)
            && let Some(at) = sites.iter().position(|s| s.ends_with(": include"))
        {
            sites.remove(at);
        }
        if sites.is_empty() {
            continue;
        }
        if AUDITED.contains(&name) {
            let calls: Vec<&str> = sites
                .iter()
                .filter_map(|s| Some(s.split_once(": ")?.1))
                .filter(|w| matches!(*w, "spawn" | "output" | "status" | "include" | "path"))
                .collect();
            // One spawn each: the logged one, and no unscanned source.
            assert_eq!(calls, ["spawn"], "{name}: {sites:?}");
            spawning.insert(name);
        } else {
            unaudited.push(format!("{name} {sites:?}"));
        }
    }
    assert_eq!(unaudited, Vec::<String>::new(), "unaudited spawn sites");
    // The scan is live: it sees the spawns that are meant to be there.
    assert_eq!(spawning.into_iter().collect::<Vec<_>>(), AUDITED);
}
