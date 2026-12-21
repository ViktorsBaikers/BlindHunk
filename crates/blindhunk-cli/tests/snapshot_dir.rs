#![cfg(unix)]

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use blindhunk_cli::cli::{CliError, ErrorCode};
use blindhunk_repo::record::SnapshotRecord;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const MIB16: u64 = 16 * 1024 * 1024;
const CLASSES: [&str; 9] = [
    "policy",
    "requirements",
    "ci",
    "environment",
    "test_fixtures",
    "tests",
    "docs",
    "source",
    "unknown",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn mkfifo(path: &Path) {
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c` is a valid NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
}

/// Runs the binary and fails the test when it does not finish within five seconds.
fn run(args: &[&str], cwd: Option<&Path>) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let mut child = cmd.spawn().expect("spawn blindhunk");
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("blindhunk {args:?} did not finish within 5 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn snapshot_json(dir: &Path) -> Value {
    let out = run(
        &["snapshot", "--format", "json", dir.to_str().unwrap()],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

fn write(dir: &Path, rel: &str, bytes: &[u8]) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

/// A plain (non-Git) tree with one file for several classes.
fn plain_tree() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("proj");
    fs::create_dir(&dir).unwrap();
    write(&dir, "src/lib.rs", b"pub fn f() {}\n");
    write(&dir, "tests/t.rs", b"#[test] fn t() {}\n");
    write(&dir, "tests/fixtures/data.json", b"{\"a\":1}\n");
    write(&dir, ".blindhunk.toml", b"[policy]\n");
    write(&dir, "notes.xyz", b"\x00\x01binary");
    write(&dir, "run.sh", b"#!/bin/sh\n");
    fs::set_permissions(dir.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    (tmp, dir.canonicalize().unwrap())
}

fn entry<'a>(v: &'a Value, path: &str) -> &'a Value {
    v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == path)
        .unwrap_or_else(|| panic!("no entry {path}: {}", v["entries"]))
}

#[test]
fn plain_directory_comparison_unavailable_with_identities() {
    let (_tmp, dir) = plain_tree();
    let v = snapshot_json(&dir);
    assert_eq!(v["schema_version"], "snapshot.v1");
    assert_eq!(v["root"]["kind"], "directory");
    assert_eq!(v["root"]["root_alias"], "proj");
    assert_eq!(v["selection"]["mode"], "directory");
    assert_eq!(
        v["comparison"],
        serde_json::json!({"status": "unavailable", "reason": "not a git repository"})
    );
    let head = v["identities"]["head"].as_object().unwrap();
    assert_eq!(head.len(), 9);
    for class in CLASSES {
        assert_eq!(head[class].as_str().unwrap().len(), 64, "{class}");
    }
    for side in ["base", "staged", "unstaged"] {
        assert!(v["identities"][side].is_null(), "{side}");
    }
    let paths: Vec<&str> = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            ".blindhunk.toml",
            "notes.xyz",
            "run.sh",
            "src/lib.rs",
            "tests/fixtures/data.json",
            "tests/t.rs"
        ]
    );
    let expect = [
        (
            ".blindhunk.toml",
            "policy",
            "100644",
            b"[policy]\n".as_slice(),
        ),
        ("notes.xyz", "unknown", "100644", b"\x00\x01binary"),
        ("run.sh", "source", "100755", b"#!/bin/sh\n"),
        ("src/lib.rs", "source", "100644", b"pub fn f() {}\n"),
        (
            "tests/fixtures/data.json",
            "test_fixtures",
            "100644",
            b"{\"a\":1}\n",
        ),
        ("tests/t.rs", "tests", "100644", b"#[test] fn t() {}\n"),
    ];
    for (path, class, mode, bytes) in expect {
        let e = entry(&v, path);
        assert_eq!(e["status"], "present", "{path}");
        assert_eq!(e["class"], class, "{path}");
        assert_eq!(e["new_mode"], mode, "{path}");
        assert_eq!(e["new_digest"], digest(bytes), "{path}");
        assert!(e["incomplete"].is_null(), "{path}");
        assert!(
            e["old_path"].is_null() && e["old_digest"].is_null(),
            "{path}"
        );
    }
    assert_eq!(entry(&v, "notes.xyz")["binary"], true);
    assert_eq!(entry(&v, "src/lib.rs")["binary"], false);
    assert_eq!(v["incomplete"], serde_json::json!([]));
    assert_eq!(v["ignored_paths"], serde_json::json!([]));
}

#[test]
fn directory_snapshot_validates_against_schema() {
    let (_tmp, dir) = plain_tree();
    mkfifo(&dir.join("pipe"));
    let v = snapshot_json(&dir);
    let schema: Value = serde_json::from_str(
        &fs::read_to_string(repo_root().join("schemas/snapshot.v1.schema.json")).unwrap(),
    )
    .unwrap();
    let validator = jsonschema::draft202012::options().build(&schema).unwrap();
    assert!(validator.is_valid(&v), "{:?}", validator.validate(&v));
    let typed: SnapshotRecord = serde_json::from_value(v.clone()).unwrap();
    assert_eq!(serde_json::to_value(&typed).unwrap(), v);
}

#[test]
fn snapshot_record_doc_example_validates() {
    let doc = fs::read_to_string(repo_root().join("docs/snapshot-record.md")).unwrap();
    let body = doc
        .split("```json\n")
        .nth(1)
        .unwrap()
        .split("\n```")
        .next()
        .unwrap();
    let example: Value = serde_json::from_str(body).unwrap();
    let schema: Value = serde_json::from_str(
        &fs::read_to_string(repo_root().join("schemas/snapshot.v1.schema.json")).unwrap(),
    )
    .unwrap();
    let validator = jsonschema::draft202012::options().build(&schema).unwrap();
    assert!(
        validator.is_valid(&example),
        "{:?}",
        validator.validate(&example)
    );
    assert_eq!(doc.matches("```json").count(), 1, "one example record");
}

#[test]
fn directory_ids_stable_across_runs() {
    let (_tmp, dir) = plain_tree();
    let (a, b) = (snapshot_json(&dir), snapshot_json(&dir));
    assert_eq!(a["root"], b["root"]);
    assert_eq!(a["identities"], b["identities"]);
    let want = &digest(dir.as_os_str().as_bytes())[..16];
    assert_eq!(a["root"]["root_id"], format!("BH-ROOT-{want}"));
    assert_eq!(a["root"]["worktree_id"], format!("BH-WT-{want}"));
    write(&dir, "src/lib.rs", b"changed\n");
    let c = snapshot_json(&dir);
    assert_eq!(c["root"], a["root"]);
    assert_ne!(
        c["identities"]["head"]["source"],
        a["identities"]["head"]["source"]
    );
    assert_eq!(
        c["identities"]["head"]["tests"],
        a["identities"]["head"]["tests"]
    );
}

#[test]
fn directory_symlink_target_never_read() {
    let (tmp, dir) = plain_tree();
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    mkfifo(&outside.join("fifo"));
    write(&outside, "secret.txt", b"outside bytes");
    let (to_fifo, to_file) = (outside.join("fifo"), outside.join("secret.txt"));
    symlink(&to_fifo, dir.join("link-fifo")).unwrap();
    symlink(&to_file, dir.join("link-file")).unwrap();
    symlink("../outside", dir.join("link-dir")).unwrap();
    // `run` fails the test when the walk blocks on the FIFO (5 s limit).
    let v = snapshot_json(&dir);
    for (name, target) in [
        ("link-fifo", to_fifo.as_os_str().as_bytes()),
        ("link-file", to_file.as_os_str().as_bytes()),
        ("link-dir", b"../outside".as_slice()),
    ] {
        let e = entry(&v, name);
        assert_eq!(e["new_mode"], "120000", "{name}");
        assert_eq!(e["new_digest"], digest(target), "{name}");
        assert!(e["incomplete"].is_null(), "{name}");
    }
    assert!(
        !v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"].as_str().unwrap().starts_with("link-dir/")),
        "a directory symlink must not be descended"
    );
}

#[test]
fn directory_oversized_file_is_incomplete_too_large() {
    let (_tmp, dir) = plain_tree();
    for (name, len) in [("over.bin", MIB16 + 1), ("exact.bin", MIB16)] {
        fs::File::create(dir.join(name))
            .unwrap()
            .set_len(len)
            .unwrap();
    }
    // A mode-000 file cannot be opened, so `too_large` here proves the size check ran without a read.
    // SAFETY: `geteuid` has no preconditions.
    let unopenable = unsafe { libc::geteuid() } != 0;
    if unopenable {
        let path = dir.join("noperm.bin");
        fs::File::create(&path).unwrap().set_len(MIB16 + 1).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    }
    let v = snapshot_json(&dir);
    if unopenable {
        assert_eq!(entry(&v, "noperm.bin")["incomplete"], "too_large");
    }
    let over = entry(&v, "over.bin");
    assert_eq!(over["incomplete"], "too_large");
    assert!(over["new_digest"].is_null() && over["binary"].is_null());
    assert_eq!(over["new_mode"], "100644");
    assert_eq!(
        v["incomplete"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["path"] == "over.bin")
            .collect::<Vec<_>>(),
        [&serde_json::json!({"side": "head", "path": "over.bin", "reason": "too_large"})]
    );
    let exact = entry(&v, "exact.bin");
    assert!(exact["incomplete"].is_null(), "16 MiB exactly is readable");
    assert_eq!(exact["new_digest"], digest(&vec![0u8; MIB16 as usize]));
}

#[test]
fn directory_fifo_is_unreadable_not_opened() {
    let (_tmp, dir) = plain_tree();
    mkfifo(&dir.join("pipe"));
    let v = snapshot_json(&dir);
    let e = entry(&v, "pipe");
    assert_eq!(e["incomplete"], "unreadable");
    assert!(e["new_digest"].is_null() && e["new_mode"].is_null() && e["binary"].is_null());
    assert_eq!(
        v["incomplete"],
        serde_json::json!([{"side": "head", "path": "pipe", "reason": "unreadable"}])
    );
}

#[test]
fn snapshot_text_format_summarizes_identities() {
    let (_tmp, dir) = plain_tree();
    mkfifo(&dir.join("pipe"));
    write(&dir, "odd\nname.rs", b"x");
    let out = run(&["snapshot", dir.to_str().unwrap()], None);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let v = snapshot_json(&dir);
    let root = &v["root"];
    assert_eq!(
        lines[0],
        format!(
            "root {} {} {} worktree {}",
            root["root_id"].as_str().unwrap(),
            root["root_alias"].as_str().unwrap(),
            root["kind"].as_str().unwrap(),
            root["worktree_id"].as_str().unwrap()
        )
    );
    assert_eq!(lines[1], "comparison unavailable: not a git repository");
    let table_start = lines
        .iter()
        .position(|l| *l == "status\tmode\tpath\tincomplete")
        .unwrap();
    let ident_start = lines
        .iter()
        .position(|l| l.starts_with("identity "))
        .unwrap();
    assert!(1 < table_start && table_start < ident_start, "{text}");
    let rows = &lines[table_start + 1..ident_start];
    assert_eq!(rows.len(), 8, "{rows:?}");
    assert!(rows.contains(&"present\t100755\trun.sh\t-"), "{rows:?}");
    assert!(rows.contains(&"present\t-\tpipe\tunreadable"), "{rows:?}");
    assert!(
        rows.contains(&"present\t100644\todd\\u{a}name.rs\t-"),
        "{rows:?}"
    );
    let idents = &lines[ident_start..];
    assert_eq!(idents.len(), 9, "{idents:?}");
    for (line, class) in idents.iter().zip(CLASSES) {
        let want = v["identities"]["head"][class].as_str().unwrap();
        assert_eq!(*line, format!("identity head {class} {want}"));
    }
}

#[test]
fn snapshot_path_argument_defaults_to_cwd() {
    let (tmp, dir) = plain_tree();
    let other = tmp.path().join("other");
    fs::create_dir(&other).unwrap();
    let json = |cwd: &Path| -> Value {
        let out = run(&["snapshot", "--json"], Some(cwd));
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let here = json(&dir);
    assert_eq!(here["root"], snapshot_json(&dir)["root"]);
    assert_eq!(here["root"]["root_alias"], "proj");
    let there = json(&other);
    assert_eq!(there["root"]["root_alias"], "other");
    assert_ne!(there["root"]["root_id"], here["root"]["root_id"]);
    assert_eq!(there["entries"], serde_json::json!([]));
    // PATH wins over the cwd.
    let out = run(&["snapshot", "--json", dir.to_str().unwrap()], Some(&other));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["root"], here["root"]);
}

#[test]
fn snapshot_path_errors_use_the_error_emitter() {
    let (_tmp, dir) = plain_tree();
    let file = dir.join("src/lib.rs");
    for bad in [dir.join("missing"), file] {
        let out = run(&["snapshot", "--json", bad.to_str().unwrap()], None);
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        assert!(out.stdout.is_empty());
        let v: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(v["error"]["code"], "io_error", "{v}");
        assert_eq!(
            v["error"]["remedy"], "check that the path exists and is readable",
            "{v}"
        );
        assert_eq!(v["error"]["retryable"], false);
    }
}

#[test]
fn snapshot_usage_errors_name_the_snapshot_command() {
    let help = "`blindhunk snapshot --help`";
    let out = run(&["snapshot", "--format", "xml"], None);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(
        text.ends_with(&format!(
            "remedy: {help} lists the accepted values and flags\n"
        )),
        "{text}"
    );
    let out = run(&["snapshot", "--format", "text", "--json"], None);
    let v: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(v["error"]["code"], "conflicting_arguments", "{v}");
    assert_eq!(
        v["error"]["remedy"],
        format!("drop one of the conflicting options; see {help}"),
        "{v}"
    );
    let out = run(&["snapshot", "--format", "xml", "--json"], None);
    let v: Value = serde_json::from_slice(&out.stderr).unwrap();
    let remedy = v["error"]["remedy"].as_str().unwrap();
    assert!(remedy.contains(help) && !remedy.contains("demo"), "{v}");
}

fn error_json(code: ErrorCode) -> Value {
    let mut buf = Vec::new();
    CliError::new(code, "msg").print(true, &mut buf);
    serde_json::from_slice(&buf).unwrap()
}

const NEW_CODES: [(&str, u8, &str); 7] = [
    (
        "invalid_revision",
        3,
        "check the spelling of the revision, then run `git fetch --all --tags` if it is a remote revision",
    ),
    (
        "missing_merge_base",
        3,
        "compare two explicit revisions with `blindhunk snapshot --base <A> --head <B>`",
    ),
    (
        "shallow_history",
        3,
        "fetch the missing history with `git fetch --unshallow`",
    ),
    (
        "unknown_task_start",
        3,
        "pick one of the IDs in `details.task_start_ids`",
    ),
    (
        "ambiguous_root",
        3,
        "pass a full root ID from `details.root_ids`",
    ),
    (
        "store_error",
        3,
        "fix the store path or file named in the message, then rerun",
    ),
    (
        "store_busy",
        2,
        "retry when the other blindhunk process using the store has finished",
    ),
];

#[test]
fn error_codes_have_remedy_retryable_and_docs() {
    let readme = fs::read_to_string(repo_root().join("README.md")).unwrap();
    let section = readme.split("\n## Errors").nth(1).unwrap();
    let section = section.split("\n## ").next().unwrap();
    let rows: Vec<Vec<&str>> = section
        .lines()
        .filter(|l| l.starts_with("| `"))
        .map(|l| l.split('|').map(str::trim).collect())
        .collect();
    for (name, exit, remedy) in NEW_CODES {
        let code = ErrorCode::ALL
            .into_iter()
            .find(|c| c.as_str() == name)
            .unwrap_or_else(|| panic!("{name} is not in ErrorCode::ALL"));
        let e = error_json(code);
        assert_eq!(e["error"]["remedy"], remedy, "{name}");
        assert_eq!(e["error"]["exit_code"], exit, "{name}");
    }
    for code in ErrorCode::ALL {
        let e = &error_json(code)["error"];
        let name = code.as_str();
        assert!(
            e["remedy"].as_str().is_some_and(|r| !r.is_empty()),
            "{name}"
        );
        assert_eq!(e["retryable"], name == "store_busy", "{name}");
        let exit = if name == "store_busy" { 2 } else { 3 };
        assert_eq!(e["exit_code"], exit, "{name}");
        let row = rows
            .iter()
            .find(|r| r[1] == format!("`{name}`"))
            .unwrap_or_else(|| panic!("README §Errors lacks {name}"));
        assert_eq!(row[2], exit.to_string(), "README exit code for {name}");
        assert!(!row[3].is_empty(), "README description for {name}");
    }
}

#[test]
fn snapshot_help_lists_exit_and_error_codes() {
    let out = run(&["snapshot", "--help"], None);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let help = String::from_utf8(out.stdout).unwrap();
    for line in ["0  ", "2  ", "3  "] {
        assert!(
            help.contains(&format!("  {line}")),
            "exit line {line:?}:\n{help}"
        );
    }
    let applicable = [
        "invalid_argument",
        "unknown_argument",
        "conflicting_arguments",
        "io_error",
        "invalid_revision",
        "missing_merge_base",
        "shallow_history",
        "unknown_task_start",
        "ambiguous_root",
        "store_error",
        "store_busy",
    ];
    for name in applicable {
        let exit = if name == "store_busy" { 2 } else { 3 };
        assert!(
            help.contains(&format!("{name} (exit {exit})")),
            "{name}:\n{help}"
        );
    }
    assert!(help.contains("[PATH]"), "{help}");
}
