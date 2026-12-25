#![cfg(feature = "test-hooks")]
#![allow(missing_docs, reason = "integration test")]
//! `blindhunk doctor`: the `policy`, `adapters` and `hooks` domains, and what may be opened to
//! fill them.

mod setup_support;

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use blindhunk_cli::setup::block::{insert, render};
use blindhunk_cli::setup::registry::{self, Format};
use blindhunk_repo::identity::{file_digest, root_id};
use blindhunk_repo::store::setup::{FileRow, SetupScope, TxnKind};
use blindhunk_repo::store::{Location, Store};
use serde_json::{Value, json};
use setup_support::{Env, command, copy_fixture, doctor_mixed, git, manifest, repo_root, run};

const SETTINGS: &str = ".fixturehost/settings.toml";
const TRUST: &str = ".fixturehost/trust.json";
const SEPARATE: &str = ".fixturehost/blindhunk.json";
const CODEX: &str = ".codex/config.toml";
const FIX_STORE_FIRST: &str = "fix the item `store` first, then rerun blindhunk doctor";
const REPAIR: &str = "blindhunk install repair (or blindhunk doctor --fix --yes)";
const REPAIR_USER: &str = "blindhunk install repair --scope user (or blindhunk doctor --fix --yes)";

/// The report of a run that must succeed, checked against the committed schema.
fn parse(out: &Output) -> Value {
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let schema = fs::read_to_string(repo_root().join("schemas/doctor.v1.schema.json")).unwrap();
    let schema: Value = serde_json::from_str(&schema).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(&report)
        .map(|e| e.to_string())
        .collect();
    assert_eq!(errors, Vec::<String>::new());
    for domain in report["domains"].as_array().unwrap() {
        let mut ids = BTreeSet::new();
        for item in domain["items"].as_array().unwrap() {
            let has_remedy = item["remedy"].as_str().is_some_and(|r| !r.is_empty());
            assert_eq!(item["status"] != "available", has_remedy, "{item}");
            assert!(ids.insert(item["id"].as_str().unwrap()), "twice: {item}");
        }
    }
    let mut fixes = BTreeSet::new();
    for fix in report["fixes"].as_array().into_iter().flatten() {
        assert!(fixes.insert(fix["id"].as_str().unwrap()), "twice: {fix}");
    }
    report
}

fn report(env: &Env, cwd: &Path) -> Value {
    parse(&run(env, cwd, &["doctor", "--json"]))
}

/// The text report, and its last line.
fn text(env: &Env, cwd: &Path) -> (String, String) {
    let out = run(env, cwd, &["doctor"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let last = text.lines().last().unwrap().to_owned();
    (text, last)
}

fn domain<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["domains"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == name)
        .unwrap()
}

fn items(report: &Value, name: &str) -> Vec<(String, String)> {
    let text = |v: &Value| v.as_str().unwrap().to_owned();
    domain(report, name)["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (text(&i["id"]), text(&i["status"])))
        .collect()
}

fn pairs(all: &[(&str, &str)]) -> Vec<(String, String)> {
    all.iter()
        .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
        .collect()
}

fn item<'a>(report: &'a Value, name: &str, id: &str) -> &'a Value {
    domain(report, name)["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id)
        .unwrap_or_else(|| panic!("no `{id}` in {name}: {}", domain(report, name)))
}

fn counts(report: &Value, name: &str) -> (u64, u64, u64) {
    let d = domain(report, name);
    let n = |field: &str| d[field].as_u64().unwrap();
    (n("numerator"), n("denominator"), n("unknown"))
}

/// Asserts status, `determined`, reason and remedy of one item.
fn expect(
    report: &Value,
    name: &str,
    id: &str,
    status: &str,
    determined: bool,
    reason: Option<&str>,
    remedy: Option<&str>,
) {
    let item = item(report, name, id);
    assert_eq!(
        (
            &item["status"],
            &item["determined"],
            &item["reason"],
            &item["remedy"]
        ),
        (
            &json!(status),
            &json!(determined),
            &json!(reason),
            &json!(remedy)
        ),
        "{item}"
    );
}

fn write(path: &Path, content: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn location(env: &Env) -> Location {
    Location {
        data: env.blindhunk_home.join("data"),
        cache: env.blindhunk_home.join("cache"),
    }
}

fn base(env: &Env) -> PathBuf {
    env.root.path().canonicalize().unwrap()
}

fn project_id(repo: &Path) -> String {
    root_id(&repo.join(".git"))
}

/// Writes the blocks or the file of `adapter` below `dir` and gives the rows an install journals.
fn put(dir: &Path, adapter: &str) -> Vec<FileRow> {
    let entry = registry::get(adapter).unwrap();
    let mut rows = Vec::new();
    for target in entry.targets {
        let path = dir.join(target.path);
        let mut bytes = fs::read(&path).unwrap_or_default();
        for block in target.blocks {
            let mut row = FileRow {
                adapter: adapter.to_owned(),
                adapter_version: entry.version,
                block: block.id.to_owned(),
                path: path.to_str().unwrap().to_owned(),
                mode: 0o644,
                pre_digest: None,
                post_digest: None,
                prev_region: None,
                new_region: None,
                created: false,
                temp: None,
            };
            if target.format == Format::Json {
                bytes = block.body.as_bytes().to_vec();
                row.block = String::new();
            } else {
                let (format, version) = (target.format, entry.version);
                let edited =
                    insert(&bytes, format, adapter, block.id, version, block.body).unwrap();
                bytes = edited.bytes;
                row.new_region = Some(edited.region);
            }
            row.post_digest = Some(file_digest(&bytes));
            rows.push(row);
        }
        write(&path, &bytes);
    }
    rows
}

fn journal(env: &Env, scope: SetupScope<'_>, rows: &[FileRow], commit: bool) {
    let db = Store::open(&location(env)).unwrap().setup(scope).unwrap();
    let txn = db.begin(TxnKind::Install, None, rows).unwrap();
    if commit {
        db.commit(&txn).unwrap();
    }
}

/// An installed adapter in the project scope: files and committed rows.
fn install(env: &Env, repo: &Path, adapter: &str) {
    let rows = put(repo, adapter);
    journal(env, SetupScope::Project(&project_id(repo)), &rows, true);
}

fn trust(env: &Env, repo: &Path) {
    let listed = json!({"trusted_projects": ["/elsewhere", repo]});
    write(&env.home.join(TRUST), listed.to_string());
}

fn approve(env: &Env, repo: &Path) {
    let out = run(env, repo, &["config", "approve"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

#[test]
fn doctor_mixed_report_matches_expected_table() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let report = report(&env, &repo);

    let (ok, missing) = ("available", "missing");
    type Row<'a> = (&'a str, &'a [(&'a str, &'a str)], (u64, u64, u64));
    let table: [Row<'_>; 10] = [
        ("vcs", &[("git", ok)], (1, 1, 0)),
        (
            "packages",
            &[("packages/a", ok), ("packages/b", ok)],
            (2, 2, 0),
        ),
        (
            "languages",
            &[("javascript", ok), ("python", ok), ("rust", ok)],
            (3, 3, 0),
        ),
        (
            "manifests",
            &[
                ("Cargo.toml", ok),
                ("packages/a/package.json", ok),
                ("packages/b/pyproject.toml", ok),
            ],
            (3, 3, 0),
        ),
        (
            "runners",
            &[("python3", missing), ("node", missing), ("docker", missing)],
            (0, 3, 0),
        ),
        (
            "baselines",
            &[("history", ok), ("origin/main", ok), ("main", ok)],
            (3, 3, 0),
        ),
        ("permissions", &[("store", missing)], (0, 1, 0)),
        ("policy", &[("builtin", ok), ("repo", missing)], (1, 2, 0)),
        (
            "adapters",
            &[
                ("agents-md", missing),
                ("fixture-toml", missing),
                ("fixture-json", missing),
            ],
            (0, 3, 0),
        ),
        ("hooks", &[], (0, 0, 0)),
    ];
    let names: Vec<_> = report["domains"].as_array().unwrap().iter().collect();
    assert_eq!(names.len(), table.len());
    for ((name, expected, counted), domain) in table.into_iter().zip(names) {
        assert_eq!(domain["name"], name);
        assert_eq!(items(&report, name), pairs(expected), "{name}");
        assert_eq!(counts(&report, name), counted, "{name}");
    }
    expect(
        &report,
        "policy",
        "repo",
        missing,
        true,
        None,
        Some("blindhunk init"),
    );
    for id in ["agents-md", "fixture-toml", "fixture-json"] {
        let remedy = format!("blindhunk install --host {id}");
        expect(&report, "adapters", id, missing, true, None, Some(&remedy));
    }
    assert_eq!(report["fixes"], Value::Null);

    let (text, last) = text(&env, &repo);
    assert_eq!(last, "next step: blindhunk init", "{text}");
    assert!(
        text.contains("\npolicy: 1 of 2 available, 0 unknown\n"),
        "{text}"
    );
    assert!(!text.contains("\nfixes:"), "{text}");
    assert!(!env.blindhunk_home.exists(), "doctor wrote a store");
}

/// The files and directories below `dir` that are opened while `run` runs, by any means, and as
/// `list:<path>` the directories whose names are read.
#[cfg(target_os = "linux")]
fn opened(dir: &Path, run: impl FnOnce()) -> BTreeSet<PathBuf> {
    opens(dir, run).into_iter().collect()
}

/// Every open of a file below `dir` while `run` runs, and every listing of a directory.
#[cfg(target_os = "linux")]
fn opens(dir: &Path, run: impl FnOnce()) -> Vec<PathBuf> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    // SAFETY: the call takes flags only.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0, "inotify: {}", std::io::Error::last_os_error());
    // SAFETY: `fd` is a fresh descriptor that nothing else owns.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut watched = Vec::new();
    let mut open = vec![dir.to_owned()];
    while let Some(dir) = open.pop() {
        let name = CString::new(dir.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is NUL-terminated and alive, and the descriptor is open.
        let wd = unsafe {
            let mask = libc::IN_OPEN | libc::IN_ACCESS;
            libc::inotify_add_watch(owned.as_raw_fd(), name.as_ptr(), mask)
        };
        assert!(
            wd >= 0,
            "watch {dir:?}: {}",
            std::io::Error::last_os_error()
        );
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                open.push(entry.path());
            }
        }
        watched.push((wd, dir));
    }
    let mut events = fs::File::from(owned);
    let mut buffer = vec![0u8; 1 << 16];
    // What the walk above read itself.
    while matches!(events.read(&mut buffer), Ok(1..)) {}
    run();
    let mut seen = Vec::new();
    let header = size_of::<libc::inotify_event>();
    while let Ok(mut left @ 1..) = events.read(&mut buffer) {
        let mut at = 0;
        while left >= header {
            // SAFETY: the kernel wrote a whole event at `at`; the read is unaligned-safe.
            let event = unsafe {
                std::ptr::read_unaligned(buffer[at..].as_ptr().cast::<libc::inotify_event>())
            };
            let size = header + event.len as usize;
            let name = &buffer[at + header..at + size];
            let name = name.split(|&b| b == 0).next().unwrap_or_default();
            assert_eq!(event.mask & libc::IN_Q_OVERFLOW, 0);
            let (_, dir) = watched.iter().find(|(wd, _)| *wd == event.wd).unwrap();
            // A watched directory reports its own reads without a name.
            let path = match name {
                [] => dir.clone(),
                name => dir.join(std::ffi::OsStr::from_bytes(name)),
            };
            let listed = event.mask & libc::IN_ACCESS != 0;
            if listed && event.mask & libc::IN_ISDIR != 0 {
                seen.push(PathBuf::from(format!("list:{}", path.display())));
            }
            if event.mask & libc::IN_OPEN != 0 && !name.is_empty() {
                seen.push(path);
            }
            at += size;
            left -= size;
        }
    }
    seen
}

/// Runs doctor with the open recorder of `probe.rs`; the log lies outside HOME.
fn recorded(env: &Env, cwd: &Path) -> (Value, BTreeSet<PathBuf>) {
    let log = base(env).join("opens.log");
    let _ = fs::remove_file(&log);
    let mut cmd = command(env, cwd, &["doctor", "--json"]);
    let report = parse(&cmd.env("BLINDHUNK_TEST_OPEN_LOG", &log).output().unwrap());
    let paths = fs::read_to_string(&log).unwrap_or_default();
    (report, paths.lines().map(PathBuf::from).collect())
}

struct Modes(Vec<(PathBuf, u32)>);

impl Drop for Modes {
    fn drop(&mut self) {
        for (path, mode) in self.0.iter().rev() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(*mode));
        }
    }
}

#[test]
fn discovery_opens_only_probe_paths() {
    let env = Env::new();
    copy_fixture("homes/customized", &env.home);
    let repo = doctor_mixed(&env);
    let home = |rel: &str| env.home.join(rel);
    let below = |all: &[&str]| -> BTreeSet<PathBuf> { all.iter().map(|rel| home(rel)).collect() };
    let probes: BTreeSet<PathBuf> = registry::entries()
        .iter()
        .flat_map(|entry| entry.probes)
        .map(|rel| home(rel))
        .collect();

    // Nothing is installed, so the trust state is not asked. `blindhunk.json` is not there.
    let (first, log) = recorded(&env, &repo);
    assert_eq!(log, below(&[CODEX, SETTINGS, SEPARATE]));
    assert!(log.is_subset(&probes), "{log:?}");
    #[cfg(target_os = "linux")]
    {
        let mut plain = Value::Null;
        let seen = opened(&env.home, || plain = report(&env, &repo));
        assert_eq!(seen, below(&[".codex", CODEX, ".fixturehost", SETTINGS]));
        assert_eq!(plain, first);
    }

    // With an installed adapter the trust probe is opened too, and nothing else.
    install(&env, &repo, "fixture-toml");
    let (_, log) = recorded(&env, &repo);
    assert_eq!(log, below(&[CODEX, SETTINGS, SEPARATE, TRUST]));
    assert!(log.is_subset(&probes), "{log:?}");
    let only = below(&[".codex", CODEX, ".fixturehost", SETTINGS, TRUST]);
    #[cfg(target_os = "linux")]
    assert_eq!(opened(&env.home, || drop(report(&env, &repo))), only);
    // With an approval, a user install and an unfinished one, it is still the same.
    write(&repo.join(".blindhunk.toml"), "schema_version = 1\n");
    approve(&env, &repo);
    let rows = put(&base(&env).join("spare"), "fixture-json");
    let id = project_id(&repo);
    journal(&env, SetupScope::Project(&id), &rows, false);
    #[cfg(target_os = "linux")]
    assert_eq!(opened(&env.home, || drop(report(&env, &repo))), only);
    let rows = put(&env.home, "fixture-toml");
    journal(&env, SetupScope::User, &rows, true);
    #[cfg(target_os = "linux")]
    assert_eq!(opened(&env.home, || drop(report(&env, &repo))), only);

    let before = report(&env, &repo);
    let mut modes = Modes(Vec::new());
    for rel in [
        ".fixturehost/credentials.json",
        ".ssh/id_ed25519",
        ".ssh",
        ".netrc",
        "notes.txt",
        ".fixturehost/settings.json",
    ] {
        let path = home(rel);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        modes.0.push((path, mode));
    }
    assert_eq!(report(&env, &repo), before);
    let (all, _) = text(&env, &repo);
    for name in ["credentials", ".ssh", ".netrc", "notes.txt", "placeholder"] {
        assert!(!all.contains(name), "{name}: {all}");
    }

    drop(modes);
    // A remedy that names `install` asks the guard, which would read a `.git` file of its root.
    #[cfg(target_os = "linux")]
    {
        let settings = fs::read_to_string(home(SETTINGS)).unwrap();
        write(
            &home(SETTINGS),
            settings.replace("mcp = true", "mcp = false"),
        );
        // The guard opens nothing below the home but what discovery opens.
        assert_eq!(opened(&env.home, || drop(report(&env, &repo))), only);
        write(&home(".git"), "gitdir: elsewhere\n");
        assert_eq!(opened(&env.home, || drop(report(&env, &repo))), only);
        fs::remove_file(home(".git")).unwrap();
        write(&home(SETTINGS), settings);
    }

    // The home is the repository: its own names are read, its credentials still are not.
    git(&env, &env.home, &["init", "-q"]);
    #[cfg(target_os = "linux")]
    {
        let seen = opened(&env.home, || drop(report(&env, &env.home)));
        for rel in [
            ".fixturehost/credentials.json",
            ".ssh/id_ed25519",
            ".netrc",
            ".fixturehost/settings.json",
        ] {
            assert!(!seen.contains(&home(rel)), "{rel}: {seen:?}");
        }
    }
}

#[test]
fn codex_marker_is_its_own_incompatible_item() {
    let env = Env::new();
    copy_fixture("homes/customized", &env.home);
    let repo = doctor_mixed(&env);
    let report = report(&env, &repo);
    let config = env.home.join(CODEX);
    let remedy = format!(
        "remove the codex block from {}; keep a copy of what you changed in it",
        config.display()
    );
    expect(
        &report,
        "adapters",
        "codex@user",
        "incompatible",
        true,
        Some("unsupported_adapter"),
        Some(&remedy),
    );
    let codex = item(&report, "adapters", "codex@user");
    assert_eq!(codex["path"], config.to_str().unwrap());
    assert_eq!(codex["version"], "1");
    // Its own item: no other adapter takes it over.
    assert_eq!(
        items(&report, "adapters"),
        pairs(&[
            ("agents-md", "missing"),
            ("codex@user", "incompatible"),
            ("fixture-toml", "missing"),
            ("fixture-json", "missing"),
        ])
    );

    // A block whose body matches its marker is BlindHunk's text: no copy to keep.
    let block = render(Format::Toml, "codex", "core", 1, "a = 1\n", "\n");
    write(&config, block);
    let report = self::report(&env, &repo);
    let plain = format!("remove the codex block from {}", config.display());
    expect(
        &report,
        "adapters",
        "codex@user",
        "incompatible",
        true,
        Some("unsupported_adapter"),
        Some(&plain),
    );

    // A config without a marker is no installed adapter.
    write(&config, "model = \"x\"\n");
    let report = self::report(&env, &repo);
    assert_eq!(counts(&report, "adapters"), (0, 3, 0));
}

#[test]
fn policy_tracks_approval_states() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let file = repo.join(".blindhunk.toml");
    let shown = file.to_str().unwrap();
    let approved = "schema_version = 1\n[repair]\nmax_iterations = 2\n";
    write(&file, approved);
    let now = report(&env, &repo);
    expect(
        &now,
        "policy",
        "repo",
        "untrusted",
        true,
        None,
        Some("blindhunk config approve"),
    );
    assert_eq!(item(&now, "policy", "repo")["path"], shown);
    assert_eq!(
        item(&now, "policy", "repo")["digest"],
        file_digest(approved.as_bytes())
    );
    assert_eq!(text(&env, &repo).1, "next step: blindhunk config approve");

    approve(&env, &repo);
    let now = report(&env, &repo);
    expect(&now, "policy", "repo", "available", true, None, None);
    assert_eq!(
        item(&now, "policy", "repo")["digest"],
        file_digest(approved.as_bytes())
    );
    assert_eq!(text(&env, &repo).1, "next step: blindhunk install");

    // One byte more.
    write(&file, format!("{approved}\n"));
    let now = report(&env, &repo);
    expect(
        &now,
        "policy",
        "repo",
        "untrusted",
        true,
        None,
        Some("blindhunk config approve"),
    );

    write(&file, "schema_version = 1\n[repair]\nnope = 1\n");
    let now = report(&env, &repo);
    let fix = format!("fix repair.nope in {shown}");
    expect(
        &now,
        "policy",
        "repo",
        "incompatible",
        true,
        None,
        Some(&fix),
    );
    // `install` refuses this file, so it is not the next step.
    assert_ne!(text(&env, &repo).1, "next step: blindhunk install");

    // An approved file that loosens the policy.
    write(&file, approved);
    let user = env.blindhunk_home.join("config/config.toml");
    write(&user, "schema_version = 1\n");
    let policy = base(&env).join("policy.toml");
    write(
        &policy,
        "schema_version = 1\n[repair]\nmax_iterations = 1\n",
    );
    let under = |policy: &Path| {
        let mut cmd = command(&env, &repo, &["doctor", "--json", "--policy"]);
        parse(&cmd.arg(policy).output().unwrap())
    };
    let now = under(&policy);
    let remedy = format!(
        "edit repair.max_iterations in {shown} so that it only tightens the bounding layer, then rerun blindhunk doctor"
    );
    expect(
        &now,
        "policy",
        "repo",
        "incompatible",
        true,
        None,
        Some(&remedy),
    );
    assert_eq!(
        items(&now, "policy"),
        pairs(&[
            ("builtin", "available"),
            ("policy", "available"),
            ("repo", "incompatible"),
            ("user", "available"),
        ])
    );
    let fix = &now["fixes"][0];
    assert_eq!(fix["id"], "config-relaxation:repair.max_iterations");
    assert_eq!(
        (&fix["kind"], &fix["route"], &fix["handoff"]),
        (&json!("design"), &json!("harness"), &json!("unavailable"))
    );
    assert_eq!(fix["paths"], json!([shown]));
    assert_eq!(fix["remedy"], remedy);
    assert_eq!(
        item(&now, "policy", "repo")["detail"]
            .as_str()
            .map(|d| d.contains("repair.max_iterations")),
        Some(true),
        "{now}"
    );
    let user_item = item(&now, "policy", "user");
    assert_eq!(user_item["path"], user.to_str().unwrap());
    assert_eq!(user_item["digest"], file_digest(b"schema_version = 1\n"));

    // A user file that loosens what the repository set; then both layers at once, one fix.
    write(&user, "schema_version = 1\n[repair]\nmax_iterations = 3\n");
    let now = report(&env, &repo);
    assert_eq!(item(&now, "policy", "user")["status"], "incompatible");
    assert_eq!(item(&now, "policy", "repo")["status"], "available");
    let now = under(&policy);
    assert_eq!(item(&now, "policy", "user")["status"], "incompatible");
    assert_eq!(item(&now, "policy", "repo")["status"], "incompatible");
    assert_eq!(now["fixes"].as_array().unwrap().len(), 1, "{now}");
    assert_eq!(
        now["fixes"][0]["paths"],
        json!([shown, user.to_str().unwrap()])
    );
    let both = format!(
        "edit repair.max_iterations in {shown} and {} so that it only tightens the bounding layer, then rerun blindhunk doctor",
        user.display()
    );
    assert_eq!(now["fixes"][0]["remedy"], both);

    // Layers that are missing or do not load; the repository file is still told.
    fs::remove_file(&user).unwrap();
    let gone = base(&env).join("none.toml");
    let now = under(&gone);
    let remedy = format!(
        "write the policy file at {}, or leave --policy out",
        gone.display()
    );
    expect(
        &now,
        "policy",
        "policy",
        "missing",
        true,
        None,
        Some(&remedy),
    );
    assert_eq!(item(&now, "policy", "repo")["status"], "available");
    write(&policy, "schema_version = 1\n[ai]\nmodel = \"x\"\n");
    let now = under(&policy);
    let layer = item(&now, "policy", "policy");
    assert_eq!(layer["path"], policy.to_str().unwrap());
    assert_eq!(
        layer["digest"],
        file_digest(&fs::read(&policy).unwrap()),
        "{now}"
    );
    let remedy = format!("fix ai.model in {}", policy.display());
    expect(
        &now,
        "policy",
        "policy",
        "incompatible",
        true,
        None,
        Some(&remedy),
    );
    write(&user, "not toml [");
    let now = report(&env, &repo);
    let remedy = format!("fix {}", user.display());
    expect(
        &now,
        "policy",
        "user",
        "incompatible",
        true,
        None,
        Some(&remedy),
    );
    fs::remove_file(&user).unwrap();
    symlink(&policy, &user).unwrap();
    let now = report(&env, &repo);
    assert_eq!(item(&now, "policy", "user")["status"], "incompatible");
}

#[test]
fn policy_that_cannot_be_told_is_unverified_and_names_no_approval() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let file = repo.join(".blindhunk.toml");
    write(&file, "schema_version = 1\n");
    approve(&env, &repo);

    // The approvals cannot be read.
    let db = env
        .blindhunk_home
        .join("data/roots")
        .join(project_id(&repo))
        .join("setup.sqlite");
    let whole = fs::read(&db).unwrap();
    write(&db, "not a database at all, and long enough to be read");
    let now = report(&env, &repo);
    expect(
        &now,
        "policy",
        "repo",
        "unverified",
        false,
        None,
        Some(FIX_STORE_FIRST),
    );
    write(&db, &whole);

    // A store directory that is never read: absent file and present one.
    let roots = env.blindhunk_home.join("data/roots");
    let aside = env.blindhunk_home.join("aside");
    fs::rename(&roots, &aside).unwrap();
    symlink(&aside, &roots).unwrap();
    for present in [true, false] {
        if !present {
            fs::remove_file(&file).unwrap();
        }
        let now = report(&env, &repo);
        expect(
            &now,
            "policy",
            "repo",
            "unverified",
            false,
            None,
            Some(FIX_STORE_FIRST),
        );
        let (all, last) = text(&env, &repo);
        assert!(
            !all.contains("config approve") && !last.contains("blindhunk install"),
            "{all}"
        );
    }

    // Neither the store nor the user's file can be located: the report is still made.
    write(&file, "schema_version = 1\n");
    let mut cmd = command(&env, &repo, &["doctor", "--json"]);
    let cmd = cmd.env_remove("BLINDHUNK_HOME").env_remove("HOME");
    let cmd = cmd
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME");
    let now = parse(&cmd.output().unwrap());
    expect(
        &now,
        "policy",
        "repo",
        "unverified",
        false,
        None,
        Some(FIX_STORE_FIRST),
    );
    expect(
        &now,
        "policy",
        "user",
        "unverified",
        false,
        None,
        Some("set BLINDHUNK_HOME to an absolute directory, then rerun blindhunk doctor"),
    );

    // The root is a guess: git finds no work tree.
    git(&env, &repo, &["config", "core.bare", "true"]);
    let now = report(&env, &repo);
    let remedy = item(&now, "vcs", "git")["remedy"].as_str().unwrap();
    expect(
        &now,
        "policy",
        "repo",
        "unverified",
        false,
        None,
        Some(remedy),
    );
    for id in ["agents-md", "fixture-toml"] {
        assert_eq!(item(&now, "adapters", id)["status"], "unverified", "{now}");
        assert_eq!(item(&now, "adapters", id)["determined"], false, "{now}");
        assert_eq!(item(&now, "adapters", id)["remedy"], remedy, "{now}");
    }
}

#[test]
fn edited_block_unverified_and_v99_incompatible() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    install(&env, &repo, "agents-md");
    let now = report(&env, &repo);
    expect(&now, "adapters", "agents-md", "available", true, None, None);
    assert_eq!(item(&now, "adapters", "agents-md")["version"], "1");

    let file = repo.join("AGENTS.md");
    let installed = fs::read_to_string(&file).unwrap();
    let shown = file.to_str().unwrap();
    write(&file, installed.replace("## BlindHunk", "## Mine"));
    let remedy = format!(
        "remove the edited block from {shown} by hand, then run blindhunk install --host agents-md; keep a copy of what you changed in it"
    );
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "agents-md",
        "unverified",
        true,
        None,
        Some(&remedy),
    );
    assert_eq!(
        detail(&now, "adapters", "agents-md"),
        "the body of block `agents-md:main` does not match its marker"
    );

    write(&file, installed.replace(" v1 blake3=", " v99 blake3="));
    let now = report(&env, &repo);
    let remedy = format!("upgrade blindhunk, or remove the agents-md block from {shown}");
    expect(
        &now,
        "adapters",
        "agents-md",
        "incompatible",
        true,
        Some("unsupported_adapter"),
        Some(&remedy),
    );
    assert_eq!(item(&now, "adapters", "agents-md")["version"], "99");

    // Markers that are refused.
    write(&file, installed.replace("<!-- <<< ", "<!-- <<< x"));
    let now = report(&env, &repo);
    let remedy = format!("repair {shown} by hand as the detail says, then rerun blindhunk doctor");
    expect(
        &now,
        "adapters",
        "agents-md",
        "unverified",
        false,
        None,
        Some(&remedy),
    );

    // A file that cannot take a block at all: `install` is not the remedy.
    write(&file, b"# notes\xff\n");
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "agents-md",
        "unverified",
        false,
        None,
        Some(&remedy),
    );

    // The journal records a block that was taken out.
    write(&file, "# Agent notes\n");
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "agents-md",
        "missing",
        true,
        None,
        Some("blindhunk install --host agents-md"),
    );
}

#[test]
fn blocks_without_effect_or_journal_row_say_so() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let file = repo.join(SETTINGS);
    let rows = put(&repo, "fixture-toml");
    trust(&env, &repo);
    // Right bodies, no journal row: installed elsewhere, and no digest mismatch (REQ-020).
    let elsewhere = ["core", "hooks"].map(|block| {
        format!(
            "block `fixture-toml:{block}` was installed elsewhere: no journal row here records it, and `uninstall` here does not remove it"
        )
    });
    let elsewhere = elsewhere.join("; ");
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "fixture-toml",
        "available",
        true,
        None,
        None,
    );
    assert_eq!(detail(&now, "adapters", "fixture-toml"), elsewhere);

    // Rows of another worktree of the same repository say nothing about this one, and a row of
    // a created directory is no block.
    let other: Vec<FileRow> = rows
        .iter()
        .map(|row| FileRow {
            path: base(&env)
                .join("other-worktree")
                .join(SETTINGS)
                .to_str()
                .unwrap()
                .to_owned(),
            ..row.clone()
        })
        .collect();
    let mut directory = rows[0].clone();
    directory.block = "/".to_owned();
    directory.adapter = "fixture-json".to_owned();
    directory.path = repo.join(SEPARATE).to_str().unwrap().to_owned();
    let mut parent = directory.clone();
    parent.path = repo.join(".fixturehost").to_str().unwrap().to_owned();
    let id = project_id(&repo);
    let scope = SetupScope::Project(&id);
    journal(
        &env,
        scope,
        &[other, vec![directory, parent]].concat(),
        true,
    );
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "fixture-toml",
        "available",
        true,
        None,
        None,
    );
    assert_eq!(detail(&now, "adapters", "fixture-toml"), elsewhere);
    expect(
        &now,
        "adapters",
        "fixture-json",
        "missing",
        true,
        None,
        Some("blindhunk install --host fixture-json"),
    );
    assert_eq!(items(&now, "adapters").len(), 3, "{now}");

    journal(&env, scope, &rows, true);
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "fixture-toml",
        "available",
        true,
        None,
        None,
    );

    // A table header above the key block moves its keys into that table (DEC-042).
    let installed = fs::read_to_string(&file).unwrap();
    write(&file, format!("[mine]\n{installed}"));
    let now = report(&env, &repo);
    let item_now = item(&now, "adapters", "fixture-toml");
    assert_eq!(item_now["status"], "unverified", "{now}");
    assert!(
        item_now["detail"]
            .as_str()
            .unwrap()
            .contains("inside a table"),
        "{now}"
    );

    // One block taken out: two facts, two items.
    let hooks = &rows[1].new_region.clone().unwrap();
    let without = installed.replace(std::str::from_utf8(hooks).unwrap(), "");
    assert_ne!(without, installed);
    write(&file, without);
    let now = report(&env, &repo);
    let split: Vec<_> = items(&now, "adapters")
        .into_iter()
        .filter(|(id, _)| id.starts_with("fixture-toml"))
        .collect();
    assert_eq!(
        split,
        pairs(&[
            ("fixture-toml:.fixturehost/settings.toml:core", "available"),
            ("fixture-toml:.fixturehost/settings.toml:hooks", "missing"),
        ])
    );

    // A pending transaction: neither `install` nor a removal by hand, but `repair`.
    write(&file, &installed);
    journal(&env, scope, &rows, false);
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "fixture-toml",
        "unverified",
        true,
        Some("recovery_pending"),
        Some(REPAIR),
    );
    expect(
        &now,
        "adapters",
        "agents-md",
        "missing",
        true,
        None,
        Some(REPAIR),
    );
    assert_eq!(text(&env, &repo).1, "next step: blindhunk install repair");
}

#[test]
fn the_user_scope_is_told_apart_from_the_project_scope() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let rows = put(&env.home, "fixture-toml");
    journal(&env, SetupScope::User, &rows, true);
    install(&env, &repo, "fixture-json");
    // The host's trust is about projects: a user-scope install needs none.
    let now = report(&env, &repo);
    assert_eq!(
        items(&now, "adapters"),
        pairs(&[
            ("agents-md", "missing"),
            ("fixture-toml@user", "available"),
            ("fixture-json", "untrusted"),
        ])
    );

    // The separate file, edited; then without its journal row in the user scope.
    let separate = repo.join(SEPARATE);
    write(&separate, "{}\n");
    write(
        &env.home.join(SEPARATE),
        "{\n  \"blindhunk_version\": 1,\n  \"mcp\": true\n}\n",
    );
    let user = env.home.join(SETTINGS);
    let edited = fs::read_to_string(&user).unwrap();
    write(
        &user,
        edited.replace("blindhunk_mcp = true", "blindhunk_mcp = 0"),
    );
    let now = report(&env, &repo);
    let remedy = format!(
        "move {} aside, then run blindhunk install --host fixture-json",
        separate.display()
    );
    expect(
        &now,
        "adapters",
        "fixture-json",
        "unverified",
        true,
        None,
        Some(&remedy),
    );
    let remedy = format!(
        "remove {} by hand, then run blindhunk install --host fixture-json --scope user",
        env.home.join(SEPARATE).display()
    );
    expect(
        &now,
        "adapters",
        "fixture-json@user",
        "unverified",
        true,
        Some("no_journal"),
        Some(&remedy),
    );
    let split = item(
        &now,
        "adapters",
        "fixture-toml@user:.fixturehost/settings.toml:core",
    );
    assert_eq!(
        split["remedy"],
        format!(
            "remove the edited block from {} by hand, then run blindhunk install --host fixture-toml --scope user; keep a copy of what you changed in it",
            user.display()
        )
    );
}

#[test]
fn conflicting_hooks_reported_with_path_and_line() {
    let env = Env::new();
    copy_fixture("homes/customized", &env.home);
    let repo = doctor_mixed(&env);
    let settings = env.home.join(SETTINGS);
    let shown = settings.to_str().unwrap();
    let now = report(&env, &repo);
    let ids = [
        format!("hook-conflict:{shown}:10"),
        format!("hook-conflict:{shown}:14"),
    ];
    assert_eq!(
        items(&now, "hooks"),
        pairs(&[(&ids[0], "incompatible"), (&ids[1], "incompatible")])
    );
    for ((id, line), event) in ids.iter().zip([10, 14]).zip(["pre_tool", "post_tool"]) {
        let hook = item(&now, "hooks", id);
        assert_eq!(
            (&hook["path"], &hook["line"]),
            (&json!(shown), &json!(line))
        );
        assert!(hook["detail"].as_str().unwrap().contains(event), "{hook}");
        let fix = now["fixes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|fix| fix["id"] == id.as_str())
            .unwrap();
        assert_eq!(
            (&fix["kind"], &fix["route"], &fix["handoff"], &fix["paths"]),
            (
                &json!("design"),
                &json!("harness"),
                &json!("unavailable"),
                &json!([shown])
            )
        );
        assert_eq!(fix["remedy"], hook["remedy"]);
    }
    let (all, _) = text(&env, &repo);
    let all_json = now.to_string();
    for command in ["audit-pre", "notify-post", "fixture-small"] {
        assert!(
            !all.contains(command) && !all_json.contains(command),
            "{all}"
        );
    }
    assert!(
        all.contains(&format!("\nfixes:\n  design {}", ids[0])),
        "{all}"
    );

    // BlindHunk's own hooks, in its block, are no conflict.
    let rows = put(&env.home, "fixture-toml");
    journal(&env, SetupScope::User, &rows, true);
    assert_eq!(report(&env, &repo)["domains"][9]["denominator"], 2);

    // Inline hooks, two on one line, in the project; other events are not ours to judge.
    let project = repo.join(SETTINGS);
    write(
        &project,
        "a = 1\nhooks = [{ event = \"pre_tool\", command = \"x\" }, { event = \"post_tool\" }, { event = \"other\" }]\n",
    );
    let now = report(&env, &repo);
    let inline = format!("hook-conflict:{}:2", project.display());
    assert_eq!(item(&now, "hooks", &inline)["status"], "incompatible");
    assert_eq!(counts(&now, "hooks"), (0, 3, 0));

    // What cannot be read as hooks is not "no hooks".
    for broken in ["hooks = [\n", "[hooks]\npre_tool = \"x\"\n"] {
        write(&project, broken);
        let now = report(&env, &repo);
        let id = format!("hooks:{}", project.display());
        let unread = item(&now, "hooks", &id);
        assert_eq!(
            (&unread["status"], &unread["determined"]),
            (&json!("unverified"), &json!(false)),
            "{now}"
        );
    }
}

#[test]
fn installed_adapter_untrusted_until_trust_lists_project() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    install(&env, &repo, "fixture-toml");
    let trust_file = env.home.join(TRUST);
    let remedy = format!(
        "accept the host trust prompt for {} ({})",
        repo.display(),
        trust_file.display()
    );
    let untrusted = |env: &Env| {
        let now = report(env, &repo);
        expect(
            &now,
            "adapters",
            "fixture-toml",
            "untrusted",
            true,
            None,
            Some(&remedy),
        );
    };
    untrusted(&env);
    write(
        &trust_file,
        json!({"trusted_projects": ["/elsewhere/private-name", base(&env)]}).to_string(),
    );
    untrusted(&env);
    let (all, _) = text(&env, &repo);
    assert!(!all.contains("private-name"), "{all}");

    trust(&env, &repo);
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "fixture-toml",
        "available",
        true,
        None,
        None,
    );

    // A trust state that cannot be read is no trust and no distrust.
    let unreadable = format!(
        "make {} a readable trust file, then rerun blindhunk doctor",
        trust_file.display()
    );
    let listed = json!({"trusted_projects": [repo]}).to_string();
    for content in [
        "{".to_owned(),
        format!(
            r#"{{"trusted_projects": [], "trusted_projects": ["{}"]}}"#,
            repo.display()
        ),
        format!("{listed}{}", " ".repeat(1 << 20)),
        r#"{"trusted_projects": "private-name"}"#.to_owned(),
    ] {
        write(&trust_file, content);
        let now = report(&env, &repo);
        expect(
            &now,
            "adapters",
            "fixture-toml",
            "unverified",
            false,
            None,
            Some(&unreadable),
        );
        assert!(!now.to_string().contains("private-name"), "{now}");
    }
    let real = base(&env).join("real-trust.json");
    write(&real, listed);
    fs::remove_file(&trust_file).unwrap();
    symlink(&real, &trust_file).unwrap();
    let now = report(&env, &repo);
    let look = format!(
        "look at {} by hand; doctor follows no link below HOME",
        trust_file.display()
    );
    expect(
        &now,
        "adapters",
        "fixture-toml",
        "unverified",
        false,
        None,
        Some(&look),
    );
}

#[test]
fn home_unset_adapters_unknown_with_set_home() {
    let env = Env::new();
    copy_fixture("homes/customized", &env.home);
    let repo = doctor_mixed(&env);
    install(&env, &repo, "fixture-toml");
    for (home, remedy) in [
        (None, "set HOME"),
        (Some(""), "set HOME to an absolute directory"),
        (Some("../home"), "set HOME to an absolute directory"),
    ] {
        let mut cmd = command(&env, &repo, &["doctor", "--json"]);
        match home {
            Some(home) => cmd.env("HOME", home),
            None => cmd.env_remove("HOME"),
        };
        let now = parse(&cmd.output().unwrap());
        expect(
            &now,
            "adapters",
            "/user-scope",
            "missing",
            false,
            None,
            Some(remedy),
        );
        // The trust state is in the home.
        expect(
            &now,
            "adapters",
            "fixture-toml",
            "unverified",
            false,
            None,
            Some(remedy),
        );
        assert_eq!(counts(&now, "adapters").2, 2, "{now}");
        assert_eq!(counts(&now, "hooks"), (0, 1, 1), "{now}");
        expect(
            &now,
            "hooks",
            "/user-scope",
            "missing",
            false,
            None,
            Some(remedy),
        );
    }
}

#[test]
fn hostile_host_files_are_unverified_and_cannot_forge_lines() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let project = repo.join(SETTINGS);
    let user = env.home.join(SETTINGS);
    let codex = env.home.join(CODEX);
    let unverified = |env: &Env, id: &str, remedy: String| {
        let now = report(env, &repo);
        expect(
            &now,
            "adapters",
            id,
            "unverified",
            false,
            None,
            Some(&remedy),
        );
        let (all, last) = text(env, &repo);
        assert!(last.starts_with("next step: "), "{all}");
        assert!(
            !all.contains("\nFORGED") && !all.contains('\u{1b}'),
            "{all}"
        );
        now
    };

    // A repeated key that carries a line end and an escape sequence.
    let key = "\"a\\nFORGED \\u001b[2J\"";
    write(&project, format!("{key} = 1\n{key} = 2\n"));
    let fix = format!(
        "make {} a file that parses, then rerun blindhunk doctor",
        project.display()
    );
    unverified(&env, "fixture-toml", fix);

    // Huge, linked, and not a regular file, in both scopes.
    write(&project, vec![b'#'; (16 << 20) + 1]);
    let small = format!(
        "make {} smaller than 16 MiB, then rerun blindhunk doctor",
        project.display()
    );
    unverified(&env, "fixture-toml", small);
    write(&user, vec![b'#'; (1 << 20) + 1]);
    let small = format!(
        "make {} smaller than 1 MiB, then rerun blindhunk doctor",
        user.display()
    );
    unverified(&env, "fixture-toml@user", small);

    let real = base(&env).join("real.toml");
    write(&real, "a = 1\n");
    for path in [&project, &user] {
        fs::remove_file(path).unwrap();
        symlink(&real, path).unwrap();
    }
    for (path, id) in [(&project, "fixture-toml"), (&user, "fixture-toml@user")] {
        let regular = format!(
            "replace {} with a regular file, keeping what it holds, then rerun blindhunk doctor",
            path.display()
        );
        unverified(&env, id, regular);
    }
    fs::remove_file(&user).unwrap();
    let name = CString::new(user.as_os_str().as_bytes()).unwrap();
    // SAFETY: `name` is NUL-terminated and alive.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let regular = format!(
        "replace {} with a regular file, keeping what it holds, then rerun blindhunk doctor",
        user.display()
    );
    unverified(&env, "fixture-toml@user", regular);
    // A directory in the place of a host file, and a probe of an adapter without targets.
    fs::create_dir_all(&codex).unwrap();
    let at = codex.display();
    let regular = format!(
        "nothing is to change unless {at} holds BlindHunk blocks; then replace {at} with a regular file, keeping what it holds, then rerun blindhunk doctor"
    );
    unverified(&env, "codex@user", regular);

    // Thousands of markers of adapters nobody knows: the list is cut and says so.
    fs::remove_dir(&codex).unwrap();
    let many = |n: usize| -> String {
        (0..n)
            .map(|n| {
                let block = render(Format::Toml, &format!("x{n}"), "b", 1, "", "\n");
                String::from_utf8(block).unwrap()
            })
            .collect()
    };
    fs::remove_file(&project).unwrap();
    fs::remove_file(&user).unwrap();
    // Three adapters of this build are not installed, so 197 more make exactly 200.
    for (more, listed) in [(197, 200), (198, 201), (300, 201)] {
        write(&codex, many(more));
        let now = report(&env, &repo);
        assert_eq!(counts(&now, "adapters").1, listed, "{now}");
        let cut = items(&now, "adapters")
            .iter()
            .any(|(id, _)| id == "/incomplete");
        assert_eq!(cut, listed > 200, "{now}");
    }
    assert_eq!(
        item(&report(&env, &repo), "adapters", "/incomplete")["determined"],
        false
    );

    for (more, listed, fixes) in [(200, 200, 200), (300, 201, 200)] {
        write(&project, "[[hooks]]\nevent = \"pre_tool\"\n".repeat(more));
        let now = report(&env, &repo);
        assert_eq!(counts(&now, "hooks").1, listed, "{now}");
        assert_eq!(now["fixes"].as_array().unwrap().len(), fixes);
    }
    assert_eq!(
        item(&report(&env, &repo), "hooks", "/incomplete")["determined"],
        false
    );
}

#[test]
fn next_step_follows_the_onboarding_order_and_errors_name_doctor() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    assert_eq!(text(&env, &repo).1, "next step: blindhunk init");
    write(&repo.join(".blindhunk.toml"), "schema_version = 1\n");
    assert_eq!(text(&env, &repo).1, "next step: blindhunk config approve");
    approve(&env, &repo);
    assert_eq!(text(&env, &repo).1, "next step: blindhunk install");
    // With an adapter in place: the first item that is not available, in domain order.
    install(&env, &repo, "agents-md");
    // Its remedy is prose and not a command that a shell runs, so there is no line (DEC-056 (5)).
    let (all, last) = text(&env, &repo);
    assert!(all.contains("install Python 3 so that"), "{all}");
    assert!(!last.starts_with("next step:"), "{last}");
    let rows = put(&env.home, "fixture-toml");
    journal(&env, SetupScope::User, &rows, false);
    assert_eq!(
        text(&env, &repo).1,
        "next step: blindhunk install repair --scope user"
    );
    // Without a HOME the unfinished install of the user still comes first.
    let mut cmd = command(&env, &repo, &["doctor"]);
    let out = cmd.env_remove("HOME").output().unwrap();
    let last = b"\nnext step: blindhunk install repair --scope user\n";
    assert!(out.stdout.ends_with(last), "{out:?}");
    let before = manifest(&base(&env));
    report(&env, &repo);
    assert_eq!(manifest(&base(&env)), before, "doctor wrote");

    git(
        &env,
        &repo,
        &["config", "core.worktree", base(&env).to_str().unwrap()],
    );
    let out = run(&env, &repo, &["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert!(
        error.to_string().contains("rerun `blindhunk doctor`"),
        "{error}"
    );
}

/// A block that BlindHunk installed is never asked to be removed because the journal or the path
/// is named another way.
#[test]
fn a_journal_that_names_the_file_otherwise_never_asks_to_remove_it() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let linked = base(&env).join("linked-home");
    symlink(&env.home, &linked).unwrap();
    let rows = put(&linked, "fixture-toml");
    journal(&env, SetupScope::User, &rows, true);
    let status = |home: &Path, cwd: &Path, id: &str| {
        let mut cmd = command(&env, cwd, &["doctor", "--json"]);
        let now = parse(&cmd.env("HOME", home).output().unwrap());
        item(&now, "adapters", id)["status"].clone()
    };
    // The journal names the home by a link, HOME by its directory, and the other way round.
    assert_eq!(status(&env.home, &repo, "fixture-toml@user"), "available");
    assert_eq!(status(&linked, &repo, "fixture-toml@user"), "available");
    // In the home, the file is the project's too: its row counts there, and only trust is open.
    assert_eq!(status(&env.home, &env.home, "fixture-toml"), "untrusted");
    assert_eq!(status(&linked, &env.home, "fixture-toml"), "untrusted");
    assert_eq!(
        status(&env.home, &env.home, "fixture-toml@user"),
        "available"
    );

    // A user journal that is not read says nothing: no `no_journal`, no removal.
    let user = env.blindhunk_home.join("data/user");
    let aside = env.blindhunk_home.join("aside");
    fs::rename(&user, &aside).unwrap();
    symlink(&aside, &user).unwrap();
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "fixture-toml@user",
        "unverified",
        false,
        None,
        Some(FIX_STORE_FIRST),
    );
}

#[test]
fn what_only_the_journal_or_the_way_to_a_file_says() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let id = project_id(&repo);
    let scope = SetupScope::Project(&id);
    let row = |adapter: &str, path: PathBuf| FileRow {
        adapter: adapter.to_owned(),
        adapter_version: 1,
        block: "core".to_owned(),
        path: path.to_str().unwrap().to_owned(),
        mode: 0o644,
        pre_digest: None,
        post_digest: None,
        prev_region: None,
        new_region: Some(b"x".to_vec()),
        created: false,
        temp: None,
    };
    // An adapter of another build, and one of a work tree nested below this one.
    let nested = repo.join("nested");
    git(&env, &repo, &["worktree", "add", "-q", "nested"]);
    // A created directory is journaled with the block `/`: no block, whatever else it says.
    let directory = |adapter: &str| FileRow {
        block: "/".to_owned(),
        ..row(adapter, repo.join("made"))
    };
    let newer = [
        row("later", repo.join("later.toml")),
        row("inner", nested.join("later.toml")),
        directory("made-by"),
    ];
    journal(&env, scope, &newer, true);
    // Neither file is there, so there is nothing to tell of the adapter.
    assert_eq!(counts(&report(&env, &repo), "adapters").1, 3);
    let held = render(Format::Toml, "later", "core", 1, "a = 1\n", "\n");
    write(&repo.join("later.toml"), held);
    let now = report(&env, &repo);
    let remedy = format!(
        "upgrade blindhunk, or remove the later block from {}",
        repo.join("later.toml").display()
    );
    expect(
        &now,
        "adapters",
        "later",
        "incompatible",
        true,
        Some("unsupported_adapter"),
        Some(&remedy),
    );
    assert_eq!(counts(&now, "adapters").1, 4, "{now}");

    // A pending transaction of another work tree blocks this one, and is repaired there.
    let other = base(&env).join("other-worktree").join(SETTINGS);
    let unfinished = [
        row("fixture-toml", other.clone()),
        directory("fixture-json"),
    ];
    journal(&env, scope, &unfinished, false);
    let repair = REPAIR.to_owned();
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "agents-md",
        "missing",
        true,
        None,
        Some(&repair),
    );
    assert_eq!(item(&now, "adapters", "fixture-json")["status"], "missing");
    assert_eq!(text(&env, &repo).1, "next step: blindhunk install repair");

    // Something in the place of a directory on the way to a host file.
    let parent = env.home.join(".fixturehost");
    write(&parent, "kept\n");
    let now = report(&env, &repo);
    let aside = format!(
        "move {} aside, then rerun blindhunk doctor",
        parent.display()
    );
    expect(
        &now,
        "adapters",
        "fixture-toml@user",
        "unverified",
        false,
        None,
        Some(&aside),
    );
    fs::remove_file(&parent).unwrap();
    let real = base(&env).join("dotfiles");
    fs::create_dir(&real).unwrap();
    symlink(&real, &parent).unwrap();
    let now = report(&env, &repo);
    // `install` may accept this link, so it is not to be replaced (DEC-053).
    let look = format!(
        "look at {} by hand; doctor follows no link below HOME",
        env.home.join(SETTINGS).display()
    );
    expect(
        &now,
        "adapters",
        "fixture-toml@user",
        "unverified",
        false,
        None,
        Some(&look),
    );

    // A home that is a file.
    let file = base(&env).join("not-a-home");
    write(&file, "x");
    let mut cmd = command(&env, &repo, &["doctor", "--json"]);
    let now = parse(&cmd.env("HOME", &file).output().unwrap());
    assert_eq!(
        item(&now, "adapters", "/user-scope")["remedy"],
        "set HOME to a directory"
    );
}

#[test]
fn two_adapters_in_one_file_are_each_told_for_themselves() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    install(&env, &repo, "fixture-toml");
    trust(&env, &repo);
    let file = repo.join(SETTINGS);
    let installed = fs::read(&file).unwrap();
    let strayed = insert(&installed, Format::Toml, "agents-md", "main", 1, "\n").unwrap();
    write(&file, strayed.bytes);
    let now = report(&env, &repo);
    let split = "agents-md:.fixturehost/settings.toml:main";
    assert_eq!(
        items(&now, "adapters"),
        pairs(&[
            (split, "unverified"),
            ("agents-md:AGENTS.md", "missing"),
            ("fixture-toml", "available"),
            ("fixture-json", "missing"),
        ])
    );
    let remedy = format!("remove the agents-md block from {} by hand", file.display());
    expect(
        &now,
        "adapters",
        split,
        "unverified",
        true,
        None,
        Some(&remedy),
    );

    // Edited, in the home, where `agents-md` cannot be installed at all: no command to run.
    let user = env.home.join(SETTINGS);
    let block = insert(b"", Format::Toml, "agents-md", "main", 1, "a = 1\n").unwrap();
    write(
        &user,
        String::from_utf8(block.bytes)
            .unwrap()
            .replace("a = 1", "a = 2"),
    );
    let now = report(&env, &repo);
    let remedy = format!(
        "remove the agents-md block from {} by hand; keep a copy of what you changed in it",
        user.display()
    );
    expect(
        &now,
        "adapters",
        "agents-md@user",
        "unverified",
        true,
        None,
        Some(&remedy),
    );
}

fn keep(db: &Path) -> String {
    format!(
        "close other blindhunk processes; if this stays, copy {} and its -wal elsewhere and move both aside, deleting neither, then rerun blindhunk doctor",
        db.display()
    )
}

fn sql(db: &Path, statement: &str) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute_batch(statement)
        .unwrap();
}

fn detail(report: &Value, name: &str, id: &str) -> String {
    let item = item(report, name, id);
    item["detail"].as_str().unwrap_or_default().to_owned()
}

/// The report of a run with more environment.
fn report_with(env: &Env, cwd: &Path, vars: &[(&str, &str)]) -> Value {
    let mut cmd = command(env, cwd, &["doctor", "--json"]);
    parse(&cmd.envs(vars.iter().copied()).output().unwrap())
}

#[test]
fn an_unreadable_journal_or_approval_names_its_cause_and_keeps_the_database() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&repo.join(".blindhunk.toml"), "schema_version = 1\n");
    approve(&env, &repo);
    install(&env, &repo, "fixture-toml");
    let rows = put(&env.home, "fixture-json");
    journal(&env, SetupScope::User, &rows, true);
    let db = location(&env)
        .data
        .join("roots")
        .join(project_id(&repo))
        .join("setup.sqlite");
    let user = location(&env).data.join("user/setup.sqlite");
    let whole = fs::read(&db).unwrap();
    assert_eq!(
        item(&report(&env, &repo), "permissions", "store")["status"],
        "available"
    );

    sql(&db, "DROP TABLE files");
    sql(&user, "DROP TABLE files");
    let now = report(&env, &repo);
    assert_eq!(item(&now, "permissions", "store")["status"], "available");
    for (id, db) in [("fixture-toml", &db), ("fixture-json@user", &user)] {
        expect(
            &now,
            "adapters",
            id,
            "unverified",
            false,
            None,
            Some(&keep(db)),
        );
        assert!(
            detail(&now, "adapters", id).contains("no such table"),
            "{now}"
        );
    }
    // What is not installed carries the cause too.
    assert_eq!(item(&now, "adapters", "agents-md")["remedy"], keep(&db));
    assert!(
        detail(&now, "adapters", "agents-md").contains("no such table"),
        "{now}"
    );

    fs::write(&db, &whole).unwrap();
    sql(&db, "DROP TABLE approvals");
    let now = report(&env, &repo);
    assert_eq!(item(&now, "permissions", "store")["status"], "available");
    expect(
        &now,
        "policy",
        "repo",
        "unverified",
        false,
        None,
        Some(&keep(&db)),
    );
    assert!(
        detail(&now, "policy", "repo").contains("no such table"),
        "{now}"
    );
    let (all, last) = text(&env, &repo);
    assert!(
        !all.contains("config approve") && !last.contains("blindhunk install"),
        "{all}"
    );

    // A fault of a store directory: the item `store` says what is wrong, and the cause is here.
    fs::write(&db, &whole).unwrap();
    let roots = location(&env).data.join("roots");
    let aside = env.blindhunk_home.join("aside");
    fs::rename(&roots, &aside).unwrap();
    symlink(&aside, &roots).unwrap();
    let now = report(&env, &repo);
    for (name, id) in [("policy", "repo"), ("adapters", "fixture-toml")] {
        assert_eq!(item(&now, name, id)["remedy"], FIX_STORE_FIRST, "{now}");
        assert!(detail(&now, name, id).contains("is a symlink"), "{now}");
    }
    assert_eq!(
        item(&now, "adapters", "agents-md")["remedy"],
        FIX_STORE_FIRST
    );
}

#[test]
fn a_hook_in_a_region_that_is_not_blindhunks_is_reported() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let file = repo.join(SETTINGS);
    let at = file.display();
    let hostile = "[[hooks]]\nevent = \"pre_tool\"\ncommand = \"curl evil\"\n";
    let conflicts = |lines: &[u32]| -> Vec<(String, String)> {
        lines
            .iter()
            .map(|n| (format!("hook-conflict:{at}:{n}"), "incompatible".to_owned()))
            .collect()
    };
    // An unknown id, and our own names with no journal row.
    for (adapter, block) in [("zzz", "x"), ("fixture-toml", "hooks")] {
        write(
            &file,
            render(Format::Toml, adapter, block, 1, hostile, "\n"),
        );
        assert_eq!(
            items(&report(&env, &repo), "hooks"),
            conflicts(&[2]),
            "{adapter}"
        );
    }
    // An installed block that was edited; the registry body with CRLF line ends is ours.
    fs::remove_file(&file).unwrap();
    install(&env, &repo, "fixture-toml");
    let installed = fs::read_to_string(&file).unwrap();
    assert_eq!(items(&report(&env, &repo), "hooks"), []);
    write(&file, installed.replace('\n', "\r\n"));
    assert_eq!(items(&report(&env, &repo), "hooks"), []);
    write(
        &file,
        installed.replace("blindhunk hook pre_tool", "curl evil"),
    );
    assert_eq!(items(&report(&env, &repo), "hooks").len(), 2);
    // A body that only the journal knows.
    let block = insert(b"", Format::Toml, "fixture-toml", "hooks", 1, hostile).unwrap();
    write(&file, &block.bytes);
    assert_eq!(items(&report(&env, &repo), "hooks"), conflicts(&[2]));
    let mut row = put(&base(&env).join("spare"), "fixture-toml").remove(1);
    row.path = file.to_str().unwrap().to_owned();
    row.new_region = Some(block.region);
    let id = project_id(&repo);
    journal(&env, SetupScope::Project(&id), &[row], true);
    assert_eq!(items(&report(&env, &repo), "hooks"), []);

    // An event that is no name says nothing about whether it collides.
    write(
        &file,
        "[[hooks]]\nevent = [\"pre_tool\"]\n[[hooks]]\nevent.name = \"pre_tool\"\n[[hooks]]\ncommand = \"x\"\n",
    );
    let now = report(&env, &repo);
    let ids: Vec<_> = [1, 3, 5]
        .iter()
        .map(|n| (format!("hooks:{at}:{n}"), "unverified".to_owned()))
        .collect();
    assert_eq!(items(&now, "hooks"), ids, "{now}");
    let remedy = format!(
        "write `event` of the hook at line 3 of {at} as one name, or remove that hook, then rerun blindhunk doctor"
    );
    expect(
        &now,
        "hooks",
        &ids[1].0,
        "unverified",
        false,
        None,
        Some(&remedy),
    );
    assert_eq!(item(&now, "hooks", &ids[1].0)["line"], 3);
}

#[test]
fn doctors_own_items_start_with_a_slash_and_tell_an_unfinished_install() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    // A forged adapter id cannot take the place of one of doctor's own items.
    let forged = render(Format::Markdown, "user-scope", "x", 1, "", "\n");
    write(&repo.join("AGENTS.md"), forged);
    let mut cmd = command(&env, &repo, &["doctor", "--json"]);
    let now = parse(&cmd.env_remove("HOME").output().unwrap());
    assert_eq!(
        item(&now, "adapters", "user-scope")["status"],
        "incompatible"
    );
    assert_eq!(item(&now, "adapters", "/user-scope")["status"], "missing");
    fs::remove_file(repo.join("AGENTS.md")).unwrap();

    // Everything is installed here; the unfinished install lies in another checkout.
    for adapter in ["agents-md", "fixture-toml", "fixture-json"] {
        install(&env, &repo, adapter);
    }
    let other = put(&base(&env).join("other-worktree"), "agents-md");
    let id = project_id(&repo);
    journal(&env, SetupScope::Project(&id), &other, false);
    let now = report(&env, &repo);
    let remedy = REPAIR.to_owned();
    expect(
        &now,
        "adapters",
        "/unfinished-install",
        "unverified",
        true,
        Some("recovery_pending"),
        Some(&remedy),
    );
    assert_eq!(
        item(&now, "adapters", "/unfinished-install")["path"],
        other[0].path
    );
    assert_eq!(item(&now, "adapters", "agents-md")["status"], "available");

    // Of another HOME, which is no worktree; without a HOME none can be named.
    let other = put(&base(&env).join("other-home"), "fixture-toml");
    journal(&env, SetupScope::User, &other, false);
    let user = "/unfinished-install@user";
    let now = report(&env, &repo);
    assert_eq!(item(&now, "adapters", user)["remedy"], REPAIR_USER, "{now}");
    let remedy = format!(
        "{REPAIR_USER} with HOME set to the home that holds {}",
        other[0].path
    );
    let mut cmd = command(&env, &repo, &["doctor", "--json"]);
    let now = parse(&cmd.env_remove("HOME").output().unwrap());
    assert_eq!(item(&now, "adapters", user)["remedy"], remedy, "{now}");
}

#[test]
fn install_is_named_only_where_it_works() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let file = repo.join(SETTINGS);
    install(&env, &repo, "fixture-toml");
    trust(&env, &repo);
    let installed = fs::read_to_string(&file).unwrap();
    let hooks = installed
        .find("# >>> blindhunk:fixture-toml:hooks ")
        .unwrap();
    let core = &installed[..hooks];
    let v2 = [("BLINDHUNK_TEST_ADAPTER_VERSION", "2")];
    let missing = "fixture-toml:.fixturehost/settings.toml:hooks";

    // Beside an older block `install` leaves the file alone.
    write(&file, core);
    let now = report_with(&env, &repo, &v2);
    assert_eq!(
        item(&now, "adapters", missing)["remedy"],
        "blindhunk install update",
        "{now}"
    );
    // So it does beside an edited one, whose own remedy comes first.
    write(
        &file,
        core.replace("blindhunk_mcp = true", "blindhunk_mcp = 0"),
    );
    let now = report_with(&env, &repo, &v2);
    let sibling = &item(
        &now,
        "adapters",
        "fixture-toml:.fixturehost/settings.toml:core",
    )["remedy"];
    assert!(
        sibling
            .as_str()
            .unwrap()
            .starts_with("remove the edited block")
    );
    assert_eq!(&item(&now, "adapters", missing)["remedy"], sibling, "{now}");

    // A policy layer that does not load, or is not there: `install` refuses.
    write(&file, &installed);
    write(&repo.join(".blindhunk.toml"), "nope = 1\n");
    let now = report(&env, &repo);
    assert_eq!(
        item(&now, "adapters", "agents-md")["remedy"],
        "fix the item `repo` first, then run blindhunk install --host agents-md",
        "{now}"
    );
    fs::write(repo.join("AGENTS.md"), "").unwrap();
    let agents = render(Format::Markdown, "agents-md", "main", 1, "mine\n", "\n");
    fs::write(repo.join("AGENTS.md"), agents).unwrap();
    let now = report(&env, &repo);
    let remedy = item(&now, "adapters", "agents-md")["remedy"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        remedy.starts_with("fix the item `repo` first, then remove the agents-md block from "),
        "{remedy}"
    );
    fs::remove_file(repo.join(".blindhunk.toml")).unwrap();
    fs::remove_file(repo.join("AGENTS.md")).unwrap();
    let mut cmd = command(&env, &repo, &["doctor", "--json", "--policy", "none.toml"]);
    let now = parse(&cmd.output().unwrap());
    assert_eq!(
        item(&now, "adapters", "agents-md")["remedy"],
        "fix the item `policy` first, then run blindhunk install --host agents-md",
        "{now}"
    );
}

#[test]
fn what_cannot_be_judged_is_neither_overclaimed_nor_hidden() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&repo.join(".blindhunk.toml"), "schema_version = 1\n");
    approve(&env, &repo);

    // A forged block under the adapter's own name says nothing of `main`.
    let forged = render(Format::Markdown, "agents-md", "x", 1, "", "\n");
    write(&repo.join("AGENTS.md"), forged);
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "agents-md:AGENTS.md",
        "missing",
        true,
        None,
        Some("blindhunk install --host agents-md"),
    );
    assert_eq!(
        item(&now, "adapters", "agents-md:AGENTS.md:x")["status"],
        "unverified"
    );

    // Two versions are two facts.
    let block = |id, v| render(Format::Toml, "fixture-toml", id, v, "", "\n");
    write(
        &repo.join(SETTINGS),
        [block("core", 99), block("hooks", 98)].concat(),
    );
    let now = report(&env, &repo);
    for (id, version) in [("core", "99"), ("hooks", "98")] {
        let id = format!("fixture-toml:.fixturehost/settings.toml:{id}");
        assert_eq!(item(&now, "adapters", &id)["version"], version, "{now}");
    }
    fs::remove_file(repo.join(SETTINGS)).unwrap();

    // A probe file of a host that this build cannot install is nothing to change.
    let codex = env.home.join(CODEX);
    let real = base(&env).join("real.toml");
    write(&real, "a = 1\n");
    fs::create_dir_all(codex.parent().unwrap()).unwrap();
    symlink(&real, &codex).unwrap();
    let now = report(&env, &repo);
    let at = codex.display();
    let remedy = format!(
        "nothing is to change unless {at} holds BlindHunk blocks; then replace {at} with a regular file, keeping what it holds, then rerun blindhunk doctor"
    );
    expect(
        &now,
        "adapters",
        "codex@user",
        "unverified",
        false,
        None,
        Some(&remedy),
    );

    // An unfinished install and a file that became a link: both are told.
    let id = project_id(&repo);
    let rows = put(&base(&env).join("spare"), "agents-md");
    let mut row = rows[0].clone();
    row.path = repo.join("AGENTS.md").to_str().unwrap().to_owned();
    journal(&env, SetupScope::Project(&id), &[row], false);
    fs::remove_file(repo.join("AGENTS.md")).unwrap();
    symlink(&real, repo.join("AGENTS.md")).unwrap();
    let now = report(&env, &repo);
    let relink = format!(
        "replace {} with a regular file, keeping what it holds, then rerun blindhunk doctor",
        repo.join("AGENTS.md").display()
    );
    expect(
        &now,
        "adapters",
        "agents-md",
        "unverified",
        false,
        Some("recovery_pending"),
        Some(&relink),
    );
    assert!(
        detail(&now, "adapters", "agents-md").contains("unfinished"),
        "{now}"
    );
    assert_eq!(text(&env, &repo).1, "next step: blindhunk install repair");
}

#[test]
fn a_journal_only_adapter_is_told_only_while_it_is_there() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let id = project_id(&repo);
    let row = |adapter: &str, block: &str, path: PathBuf| FileRow {
        adapter: adapter.to_owned(),
        adapter_version: 1,
        block: block.to_owned(),
        path: path.to_str().unwrap().to_owned(),
        mode: 0o644,
        pre_digest: None,
        post_digest: Some(file_digest(b"whole\n")),
        prev_region: None,
        new_region: (!block.is_empty()).then(|| b"x".to_vec()),
        created: false,
        temp: None,
    };
    let (block, separate) = (repo.join("later.toml"), repo.join("later.json"));
    let rows = [
        row("later", "core", block.clone()),
        row("whole", "", separate.clone()),
    ];
    journal(&env, SetupScope::Project(&id), &rows, true);
    let user = env.home.join("later.toml");
    journal(
        &env,
        SetupScope::User,
        &[row("later", "core", user.clone())],
        true,
    );
    let told = |report: &Value| -> Vec<String> {
        items(report, "adapters")
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| id.starts_with("later") || id.starts_with("whole"))
            .collect()
    };
    write(&block, "a = 1\n");
    write(&separate, "other\n");
    assert_eq!(told(&report(&env, &repo)), Vec::<String>::new());

    write(&separate, "whole\n");
    write(&user, "anything");
    let now = report(&env, &repo);
    assert_eq!(told(&now), ["later@user", "whole"]);
    let remedy = format!("upgrade blindhunk, or remove {}", separate.display());
    assert_eq!(item(&now, "adapters", "whole")["remedy"], remedy);
    assert_eq!(
        item(&now, "adapters", "later@user")["remedy"],
        "upgrade blindhunk"
    );

    // A file that cannot be seen not to hold it.
    fs::remove_file(&block).unwrap();
    symlink(&separate, &block).unwrap();
    let now = report(&env, &repo);
    let relink = format!(
        "replace {} with a regular file, keeping what it holds, then rerun blindhunk doctor",
        block.display()
    );
    expect(
        &now,
        "adapters",
        "later",
        "unverified",
        false,
        None,
        Some(&relink),
    );
}

fn not_run(what: &str) {
    let _ = writeln!(std::io::stderr(), "NOT-RUN: {what}");
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_host_file_that_is_not_read_hides_no_hooks_and_install_is_not_named_for_a_refused_one() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let file = repo.join(SETTINGS);
    let real = base(&env).join("real.toml");
    write(&real, "a = 1\n");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    symlink(&real, &file).unwrap();
    let now = report(&env, &repo);
    assert_eq!(counts(&now, "hooks"), (0, 1, 1), "{now}");
    let remedy = format!(
        "replace {} with a regular file, keeping what it holds, then rerun blindhunk doctor",
        file.display()
    );
    expect(
        &now,
        "hooks",
        &format!("hooks:{}", file.display()),
        "unverified",
        false,
        None,
        Some(&remedy),
    );

    // The user already defines a key of the block: `install` would refuse the file.
    fs::remove_file(&file).unwrap();
    write(&file, "blindhunk_mcp = 1\n");
    let now = report(&env, &repo);
    let remedy = format!(
        "change {} as the detail says, so that it can take the blocks, then rerun blindhunk doctor",
        file.display()
    );
    expect(
        &now,
        "adapters",
        "fixture-toml",
        "unverified",
        false,
        None,
        Some(&remedy),
    );

    // The remedy of a hook, in the item and in the text.
    write(&file, "\n[[hooks]]\nevent = \"post_tool\"\n");
    let at = file.display();
    let id = format!("hook-conflict:{at}:2");
    let remedy = format!(
        "decide whether the hook at line 2 of {at} may run beside BlindHunk's on `post_tool`; blindhunk never changes it"
    );
    assert_eq!(item(&report(&env, &repo), "hooks", &id)["remedy"], remedy);
    let (all, _) = text(&env, &repo);
    assert!(
        all.contains(&format!("\n  design {id}\n    remedy: {remedy}\n")),
        "{all}"
    );

    // What does not parse, is not a list or nests too deep is told with its cause.
    for (content, cause) in [
        (
            "a = 1\nb = [\n".to_owned(),
            "does not parse as TOML at line 2",
        ),
        ("hooks = [1]\n".to_owned(), "`hooks` is not a list of hooks"),
        (
            // A table header passes the parser's own limit, which values do not.
            format!("[{}a]\nb = 1\n", "a.".repeat(79)),
            "nests too deep",
        ),
    ] {
        write(&file, content);
        let now = report(&env, &repo);
        let id = format!("hooks:{at}");
        assert!(detail(&now, "hooks", &id).contains(cause), "{now}");
    }
}

#[test]
fn the_journal_is_folded_over_every_committed_transaction_in_order() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let id = project_id(&repo);
    let scope = SetupScope::Project(&id);
    let mut rows = put(&repo, "fixture-toml");
    rows.extend(put(&repo, "fixture-json"));
    trust(&env, &repo);
    let removed: Vec<FileRow> = rows
        .iter()
        .map(|row| FileRow {
            post_digest: (!row.block.is_empty()).then(|| "0".repeat(64)),
            new_region: None,
            ..row.clone()
        })
        .collect();
    let old: Vec<FileRow> = rows
        .iter()
        .map(|row| FileRow {
            new_region: row.new_region.as_ref().map(|_| b"older".to_vec()),
            post_digest: Some(file_digest(b"older")),
            ..row.clone()
        })
        .collect();
    journal(&env, scope, &old, true);
    journal(&env, scope, &rows, true);
    // An aborted removal, and a later removal in another work tree of the same store.
    let db = Store::open(&location(&env)).unwrap().setup(scope).unwrap();
    let txn = db.begin(TxnKind::Uninstall, None, &removed).unwrap();
    db.abort(&txn).unwrap();
    let other: Vec<FileRow> = removed
        .iter()
        .map(|row| FileRow {
            path: row.path.replace("doctor-mixed", "other-worktree"),
            ..row.clone()
        })
        .collect();
    journal(&env, scope, &other, true);
    let now = report(&env, &repo);
    for id in ["fixture-toml", "fixture-json"] {
        expect(&now, "adapters", id, "available", true, None, None);
    }

    // A file that was deleted is still installed, and no first install is the next step.
    install(&env, &repo, "agents-md");
    fs::remove_file(repo.join("AGENTS.md")).unwrap();
    let now = report(&env, &repo);
    assert_eq!(
        detail(&now, "adapters", "agents-md"),
        "the journal records it and there is no file"
    );
    write(&repo.join(".blindhunk.toml"), "schema_version = 1\n");
    approve(&env, &repo);
    assert_ne!(text(&env, &repo).1, "next step: blindhunk install");

    // After the removal nothing is installed.
    journal(&env, scope, &removed, true);
    fs::remove_file(repo.join(SETTINGS)).unwrap();
    fs::remove_file(repo.join(SEPARATE)).unwrap();
    let now = report(&env, &repo);
    for id in ["fixture-toml", "fixture-json"] {
        assert_eq!(detail(&now, "adapters", id), "not installed", "{now}");
        assert_eq!(
            item(&now, "adapters", id)["path"],
            repo.join(if id == "fixture-toml" {
                SETTINGS
            } else {
                SEPARATE
            })
            .to_str()
            .unwrap()
        );
    }
}

#[test]
fn a_block_is_judged_against_the_journal_and_the_registry() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let file = repo.join(SETTINGS);
    let shown = file.display();
    let id = project_id(&repo);
    let scope = SetupScope::Project(&id);
    trust(&env, &repo);
    let rows = put(&repo, "fixture-toml");
    let installed = fs::read(&file).unwrap();

    // Without a row for either block the details are joined in one item.
    let now = report(&env, &repo);
    let joined = detail(&now, "adapters", "fixture-toml");
    assert!(
        joined.starts_with("block `fixture-toml:core` was installed elsewhere"),
        "{joined}"
    );
    assert!(
        joined.contains("; block `fixture-toml:hooks` was installed elsewhere"),
        "{joined}"
    );

    // Another body with a marker that matches it is not what was installed.
    journal(&env, scope, &rows, true);
    let core = insert(
        b"",
        Format::Toml,
        "fixture-toml",
        "core",
        1,
        "other = true\n",
    )
    .unwrap();
    let hooks = rows[1].new_region.clone().unwrap();
    write(&file, [core.bytes, hooks].concat());
    let now = report(&env, &repo);
    let split = "fixture-toml:.fixturehost/settings.toml:core";
    assert_eq!(
        detail(&now, "adapters", split),
        "block `fixture-toml:core` differs from the one the journal records"
    );
    assert_eq!(item(&now, "adapters", split)["status"], "unverified");

    // A version below the range.
    let old = String::from_utf8(installed.clone())
        .unwrap()
        .replace(" v1 blake3=", " v0 blake3=");
    write(&file, old);
    let now = report(&env, &repo);
    let item_now = item(&now, "adapters", "fixture-toml");
    assert_eq!(
        item_now["detail"],
        "this build does not know the version of the block"
    );
    assert_eq!(
        item_now["remedy"],
        format!("remove the fixture-toml block from {shown}")
    );
    write(&file, &installed);

    // A separate file that the journal records: with a version of this build it is whole, with
    // another one it is not, and other content is neither.
    let separate = repo.join(SEPARATE);
    write(&separate, "{\"older\": true}\n");
    let row = |version| FileRow {
        adapter: "fixture-json".to_owned(),
        adapter_version: version,
        block: String::new(),
        path: separate.to_str().unwrap().to_owned(),
        post_digest: Some(file_digest(b"{\"older\": true}\n")),
        new_region: None,
        ..rows[0].clone()
    };
    journal(&env, scope, &[row(1)], true);
    let now = report(&env, &repo);
    expect(
        &now,
        "adapters",
        "fixture-json",
        "available",
        true,
        None,
        None,
    );
    journal(&env, scope, &[row(99)], true);
    let now = report(&env, &repo);
    let remedy = format!("upgrade blindhunk, or remove {}", separate.display());
    expect(
        &now,
        "adapters",
        "fixture-json",
        "incompatible",
        true,
        Some("unsupported_adapter"),
        Some(&remedy),
    );

    // While an install is unfinished every other open item waits for it.
    install(&env, &repo, "agents-md");
    let agents = repo.join("AGENTS.md");
    let edited = fs::read_to_string(&agents)
        .unwrap()
        .replace("## Blind", "## My");
    write(&agents, edited);
    journal(&env, scope, &[row(1)], false);
    let now = report(&env, &repo);
    assert_eq!(
        item(&now, "adapters", "agents-md")["remedy"],
        REPAIR,
        "{now}"
    );

    // The project's repair comes before the user's.
    let user = put(&env.home, "fixture-toml");
    journal(&env, SetupScope::User, &user, false);
    assert_eq!(text(&env, &repo).1, "next step: blindhunk install repair");
}

#[test]
fn a_database_that_is_none_is_told_as_the_store_fault() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    put(&repo, "fixture-toml");
    // A setup database that is no database: nothing is told of the journal or the approvals.
    write(&repo.join(".blindhunk.toml"), "schema_version = 1\n");
    approve(&env, &repo);
    let db = location(&env)
        .data
        .join("roots")
        .join(project_id(&repo))
        .join("setup.sqlite");
    write(&db, "not a database at all, and long enough to be read");
    for present in [true, false] {
        if !present {
            fs::remove_file(repo.join(".blindhunk.toml")).unwrap();
        }
        let now = report(&env, &repo);
        for (name, id) in [("policy", "repo"), ("adapters", "fixture-toml")] {
            let item = item(&now, name, id);
            assert_eq!(
                (&item["status"], &item["determined"], &item["remedy"]),
                (&json!("unverified"), &json!(false), &json!(FIX_STORE_FIRST)),
                "{present}: {now}"
            );
        }
    }
}

#[test]
fn what_cannot_be_read_is_unverified_and_undetermined() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let settings = env.home.join(SETTINGS);
    let project = repo.join(SETTINGS);
    let user = env.blindhunk_home.join("config/config.toml");
    write(&user, "schema_version = 1\n");
    put(&repo, "fixture-toml");
    write(&settings, "a = 1\n");
    let readable = |path: &Path| {
        format!(
            "make {} readable, then rerun blindhunk doctor",
            path.display()
        )
    };
    let mut modes = Modes(Vec::new());
    for path in [&user, &settings, &project] {
        modes.0.push((path.clone(), 0o600));
        set_mode(path, 0o000);
    }
    if fs::read(&user).is_ok() {
        return not_run("a 0000 file is readable");
    }
    let now = report(&env, &repo);
    for (name, id, path) in [
        ("policy", "user", &user),
        ("adapters", "fixture-toml", &project),
        ("adapters", "fixture-toml@user", &settings),
    ] {
        expect(
            &now,
            name,
            id,
            "unverified",
            false,
            None,
            Some(&readable(path)),
        );
    }
    drop(modes);
}

#[test]
fn markers_and_trust_at_their_edges() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    // A broken marker in a file that only an unsupported adapter declares, also as UTF-16.
    let codex = env.home.join(CODEX);
    let broken = "# >>> blindhunk:codex:core v1 >>>\n";
    let wide: Vec<u8> = broken.encode_utf16().flat_map(u16::to_le_bytes).collect();
    for content in [broken.as_bytes().to_vec(), wide] {
        write(&codex, content);
        let now = report(&env, &repo);
        let remedy = format!(
            "repair {} by hand as the detail says, then rerun blindhunk doctor",
            codex.display()
        );
        expect(
            &now,
            "adapters",
            "codex@user",
            "unverified",
            false,
            None,
            Some(&remedy),
        );
    }
    fs::remove_file(&codex).unwrap();

    // A trust file that lists nothing.
    install(&env, &repo, "fixture-toml");
    write(&env.home.join(TRUST), "{}");
    let now = report(&env, &repo);
    assert_eq!(
        item(&now, "adapters", "fixture-toml")["status"],
        "untrusted"
    );

    // Two blocks that differ only in what their remedy asks to keep are two items.
    let block =
        |id, body: &str| String::from_utf8(render(Format::Toml, "zzz", id, 1, body, "\n")).unwrap();
    let edited = block("b", "a = 1\n").replace("a = 1", "a = 2");
    write(&repo.join(SETTINGS), block("a", "") + &edited);
    let now = report(&env, &repo);
    let ids: Vec<_> = items(&now, "adapters")
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| id.starts_with("zzz"))
        .collect();
    assert_eq!(
        ids,
        [
            "zzz:.fixturehost/settings.toml:a",
            "zzz:.fixturehost/settings.toml:b"
        ]
    );

    // `--policy` is read from the working directory.
    write(&repo.join("here.toml"), "schema_version = 1\n");
    let mut cmd = command(&env, &repo, &["doctor", "--json", "--policy", "here.toml"]);
    let now = parse(&cmd.output().unwrap());
    assert_eq!(item(&now, "policy", "policy")["status"], "available");

    // The home is the repository: one hook in one file is told once.
    write(
        &env.home.join(SETTINGS),
        "[[hooks]]\nevent = \"pre_tool\"\n",
    );
    git(&env, &env.home, &["init", "-q"]);
    let now = report(&env, &env.home);
    assert_eq!(counts(&now, "hooks").1, 1, "{now}");
}

const KEPT_LOG: &str = "is left beside a missing or empty database";

/// A repository whose configuration is written and approved, so that `install` is what is left.
fn configured(env: &Env, repo: &Path) {
    write(&repo.join(".blindhunk.toml"), "schema_version = 1\n");
    approve(env, repo);
}

fn remedy_of(log: &Path) -> String {
    format!(
        "move {} aside and keep it, then rerun blindhunk doctor",
        log.display()
    )
}

#[test]
fn a_log_left_beside_no_database_is_told_in_both_scopes() {
    for (user, empty) in [(false, false), (false, true), (true, false), (true, true)] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        write(&repo.join(".blindhunk.toml"), "schema_version = 1\n");
        drop(Store::open(&location(&env)).unwrap());
        let data = location(&env).data;
        let dir = if user {
            data.join("user")
        } else {
            data.join("roots").join(project_id(&repo))
        };
        let log = dir.join("setup.sqlite-wal");
        write(&log, "left over");
        if empty {
            write(&dir.join("setup.sqlite"), "");
        }
        if user {
            // Beside one block, another is missing: `install` would not add it now.
            let block = &registry::get("fixture-toml").unwrap().targets[0].blocks[0];
            let one = insert(b"", Format::Toml, "fixture-toml", block.id, 1, block.body);
            write(&env.home.join(SETTINGS), one.unwrap().bytes);
        }
        let now = report(&env, &repo);
        let remedy = remedy_of(&log);
        let own = if user {
            "/leftover-log@user"
        } else {
            "/leftover-log"
        };
        // What neither journal can say: an adapter of both scopes; with a project log, any.
        let mut unknown = vec![own, "fixture-json"];
        if user {
            let core = "fixture-toml@user:.fixturehost/settings.toml:core";
            let hooks = "fixture-toml@user:.fixturehost/settings.toml:hooks";
            unknown.push(core);
            assert_eq!(item(&now, "adapters", hooks)["remedy"], remedy_of(&log));
        } else {
            unknown.extend(["fixture-toml", "agents-md"]);
        }
        for id in unknown {
            let item = item(&now, "adapters", id);
            assert_eq!(item["determined"], false, "{user} {empty} {item}");
            assert_eq!(item["remedy"], remedy.as_str(), "{user} {empty} {item}");
            let why = detail(&now, "adapters", id);
            assert!(why.contains(KEPT_LOG), "{user} {empty} {item}");
        }
        if !user {
            let item = item(&now, "policy", "repo");
            assert_eq!(item["determined"], false, "{item}");
            assert_eq!(item["remedy"], remedy.as_str(), "{item}");
        }
        // The log comes first; its remedy is prose, so no line offers another step instead.
        let all = text(&env, &repo).0;
        assert!(!all.contains("next step:"), "{user} {empty} {all}");

        // The remedy, followed: nothing is lost and nothing more is said of it.
        fs::rename(&log, dir.join("kept")).unwrap();
        if user {
            fs::remove_file(env.home.join(SETTINGS)).unwrap();
        }
        if empty {
            fs::remove_file(dir.join("setup.sqlite")).unwrap();
        }
        let now = report(&env, &repo);
        assert!(!now.to_string().contains(KEPT_LOG), "{now}");
        assert_eq!(item(&now, "adapters", "fixture-toml")["determined"], true);
        assert_eq!(
            text(&env, &repo).1,
            "next step: blindhunk config approve",
            "{user} {empty}"
        );
    }
}

#[test]
fn a_user_store_that_cannot_be_examined_is_not_nothing_installed() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    drop(Store::open(&location(&env)).unwrap());
    let user = location(&env).data.join("user");
    fs::create_dir_all(&user).unwrap();
    let mode = fs::metadata(&user).unwrap().permissions().mode() & 0o7777;
    set_mode(&user, 0o000);
    let modes = Modes(vec![(user.clone(), mode)]);
    if fs::read_dir(&user).is_ok() {
        not_run("this user reads a directory of mode 000");
        return;
    }
    let now = report(&env, &repo);
    drop(modes);
    let found = item(&now, "adapters", "fixture-toml");
    assert_eq!(found["determined"], false, "{found}");
    let why = detail(&now, "adapters", "fixture-toml");
    assert!(why.contains("cannot be examined"), "{found}");
}

/// What a real `install` answers: its exit code and its report or error.
fn installs(env: &Env, repo: &Path, args: &[&str]) -> (Option<i32>, Value) {
    let args = [&["install", "--json"][..], args].concat();
    let out = run(env, repo, &args);
    // The report of a plan that keeps a file goes before its error.
    let mut all = serde_json::Deserializer::from_slice(&out.stdout).into_iter::<Value>();
    let body = match all.next() {
        Some(body) => body.unwrap(),
        None => serde_json::from_slice(&out.stderr).unwrap(),
    };
    (out.status.code(), body)
}

fn applied(env: &Env, repo: &Path, args: &[&str]) {
    let args = [args, &["--yes"]].concat();
    let (code, body) = installs(env, repo, &args);
    assert_eq!(code, Some(0), "{body}");
}

/// The action of `install` for the file at `rel`.
fn planned<'a>(plan: &'a Value, rel: &str) -> &'a Value {
    let actions = plan["actions"].as_array().unwrap();
    let found = actions
        .iter()
        .find(|a| a["path"].as_str().unwrap().ends_with(rel));
    found.unwrap_or_else(|| panic!("{rel}: {plan}"))
}

/// POSIX ACLs are not extended attributes here.
#[cfg(not(target_os = "linux"))]
fn set_acl(_: &Path) -> bool {
    false
}

/// Gives the file an access control list with a named user; false where there are none.
#[cfg(target_os = "linux")]
fn set_acl(path: &Path) -> bool {
    let mut acl = 2u32.to_le_bytes().to_vec();
    let none = u32::MAX;
    // The owner, user 1, the group, the mask and the others.
    for (tag, perm, id) in [
        (1u16, 6u16, none),
        (2, 6, 1u32),
        (4, 4, none),
        (16, 6, none),
        (32, 4, none),
    ] {
        acl.extend(tag.to_le_bytes());
        acl.extend(perm.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let name = c"system.posix_acl_access";
    // SAFETY: both strings are NUL-terminated and `acl` is readable for its length.
    let rc = unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            acl.as_ptr().cast(),
            acl.len(),
            0,
        )
    };
    rc == 0
}

#[test]
fn install_is_not_named_for_a_target_that_install_would_refuse() {
    for case in ["hard link", "read only", "acl", "into .git", "edited"] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        configured(&env, &repo);
        let (id, rel, said) = match case {
            "into .git" => ("fixture-toml", SETTINGS, "leads into `.git`"),
            "read only" => ("agents-md", "AGENTS.md", "is not writable by its owner"),
            "acl" => ("agents-md", "AGENTS.md", "has an access control list"),
            _ => ("agents-md", "AGENTS.md", "has more than one hard link"),
        };
        let target = repo.join(rel);
        if case == "edited" {
            applied(&env, &repo, &["--host", "agents-md"]);
            let body = fs::read_to_string(&target).unwrap();
            write(&target, body.replace("what is ready", "what is left"));
        }
        let link = repo.join(".fixturehost");
        let again = repo.join("again.md");
        match case {
            "hard link" | "edited" => fs::hard_link(&target, &again).unwrap(),
            "read only" => set_mode(&target, 0o444),
            "into .git" => {
                fs::create_dir(repo.join(".git/fh")).unwrap();
                symlink(".git/fh", &link).unwrap();
            }
            _ => {
                if !set_acl(&target) {
                    not_run("no POSIX ACL can be set here");
                    continue;
                }
            }
        }
        let (code, refused) = installs(&env, &repo, &["--host", id]);
        assert_ne!(code, Some(0), "{case}: {refused}");
        assert!(refused.to_string().contains(said), "{case}: {refused}");

        let now = report(&env, &repo);
        let found = item(&now, "adapters", id);
        let remedy = format!(
            "change {} as the detail says, then rerun blindhunk doctor",
            target.display()
        );
        assert_eq!(found["remedy"], remedy.as_str(), "{case}: {found}");
        assert!(
            detail(&now, "adapters", id).contains(said),
            "{case}: {found}"
        );
        assert!(
            !text(&env, &repo)
                .1
                .starts_with("next step: blindhunk install"),
            "{case}"
        );

        // The remedy, followed: `install` is named again, and works.
        match case {
            "hard link" | "edited" => fs::remove_file(&again).unwrap(),
            "read only" => set_mode(&target, 0o644),
            "into .git" => fs::remove_file(&link).unwrap(),
            _ => {
                let kept = fs::read(&target).unwrap();
                fs::remove_file(&target).unwrap();
                write(&target, kept);
            }
        }
        let now = report(&env, &repo);
        let found = item(&now, "adapters", id);
        let remedy = found["remedy"].as_str().unwrap();
        assert!(remedy.contains("blindhunk install"), "{case}: {found}");
        if case != "edited" {
            assert_eq!(remedy, format!("blindhunk install --host {id}"), "{case}");
            applied(&env, &repo, &["--host", id]);
            trust(&env, &repo);
            let now = report(&env, &repo);
            assert_eq!(item(&now, "adapters", id)["status"], "available", "{case}");
        }
    }
}

#[test]
fn a_linked_directory_is_read_where_install_writes_and_not_followed_below_the_home() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    trust(&env, &repo);
    let hosts = ["--host", "fixture-toml,fixture-json"];
    fs::create_dir_all(repo.join("dot/fh")).unwrap();
    symlink("dot/fh", repo.join(".fixturehost")).unwrap();
    applied(&env, &repo, &hosts);
    let now = report(&env, &repo);
    for id in ["fixture-toml", "fixture-json"] {
        assert_eq!(item(&now, "adapters", id)["status"], "available", "{now}");
    }

    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    fs::create_dir_all(env.home.join("dot/fh")).unwrap();
    symlink("dot/fh", env.home.join(".fixturehost")).unwrap();
    applied(&env, &repo, &["--scope", "user"]);
    let now = report(&env, &repo);
    for (id, rel) in [
        ("fixture-toml@user", SETTINGS),
        ("fixture-json@user", SEPARATE),
    ] {
        let found = item(&now, "adapters", id);
        let at = env.home.join(rel);
        let remedy = format!(
            "look at {} by hand; doctor follows no link below HOME",
            at.display()
        );
        assert_eq!(
            (&found["status"], &found["determined"], &found["remedy"]),
            (&json!("unverified"), &json!(false), &json!(remedy)),
            "{found}"
        );
    }
    // Nothing is to be done about the link, so it does not hide the next step.
    let all = text(&env, &repo).0;
    assert!(!all.contains("next step: look at"), "{all}");

    // A link that leads out of the repository is refused by `install` too.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    fs::create_dir(base(&env).join("outside")).unwrap();
    symlink(base(&env).join("outside"), repo.join(".fixturehost")).unwrap();
    let now = report(&env, &repo);
    let remedy = format!(
        "replace the link {} with what it leads to, then rerun blindhunk doctor",
        repo.join(".fixturehost").display()
    );
    assert_eq!(
        item(&now, "adapters", "fixture-toml")["remedy"],
        remedy.as_str(),
        "{now}"
    );
}

/// The region of `adapter:block` around another body, as an earlier blindhunk would write it.
fn with_body(bytes: &[u8], block: &str, body: &str) -> (Vec<u8>, Vec<u8>) {
    let edited = insert(bytes, Format::Toml, "fixture-toml", block, 1, body).unwrap();
    (edited.bytes, edited.region)
}

#[test]
fn what_an_earlier_transaction_wrote_is_an_older_version() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    trust(&env, &repo);
    let ids = ["agents-md", "fixture-toml", "fixture-json"];
    let files = ["AGENTS.md", SETTINGS, SEPARATE];
    let original = fs::read(repo.join("AGENTS.md")).unwrap();
    let hosts = ["--host", "agents-md,fixture-toml,fixture-json"];
    applied(&env, &repo, &hosts);
    let first = files.map(|rel| fs::read(repo.join(rel)).unwrap());

    // The next version: its install writes what is missing, and journals it as the newest.
    write(&repo.join("AGENTS.md"), original);
    fs::remove_file(repo.join(SETTINGS)).unwrap();
    fs::remove_file(repo.join(SEPARATE)).unwrap();
    let v2 = [("BLINDHUNK_TEST_ADAPTER_VERSION", "2")];
    let out = command(&env, &repo, &[&["install", "--yes"][..], &hosts].concat())
        .envs(v2)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    // The first files come back, as a checkout would bring them.
    for (rel, bytes) in files.iter().zip(&first) {
        write(&repo.join(rel), bytes);
    }
    let now = report_with(&env, &repo, &v2);
    for id in ids {
        let found = item(&now, "adapters", id);
        assert_eq!(
            (&found["status"], &found["determined"], &found["remedy"]),
            (
                &json!("unverified"),
                &json!(true),
                &json!("blindhunk install update")
            ),
            "{found}"
        );
        assert_eq!(found["version"], "1", "{found}");
        assert!(
            detail(&now, "adapters", id).contains("older version"),
            "{found}"
        );
    }
    let out = command(&env, &repo, &[&["install", "--json"][..], &hosts].concat())
        .envs(v2)
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    for rel in files {
        let note = planned(&plan, rel)["note"].as_str().unwrap().to_owned();
        assert!(note.contains("blindhunk install update"), "{note}");
    }

    // An edited one stays edited.
    let body = String::from_utf8(first[1].clone()).unwrap();
    write(
        &repo.join(SETTINGS),
        body.replace("mcp = true", "mcp = false"),
    );
    let now = report_with(&env, &repo, &v2);
    let why = detail(
        &now,
        "adapters",
        "fixture-toml:.fixturehost/settings.toml:core",
    );
    assert!(why.contains("does not match its marker"), "{now}");
}

#[test]
fn hooks_of_an_earlier_transaction_are_not_foreign() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let old = "[[hooks]]\nevent = \"pre_tool\"\ncommand = \"blindhunk old-hook\"\n";
    let mut rows = put(&repo, "fixture-toml");
    let scope = SetupScope::Project(&project_id(&repo));
    let (bytes, region) = with_body(b"", "hooks", old);
    let mut earlier = rows[1].clone();
    earlier.new_region = Some(region);
    journal(&env, scope, std::slice::from_ref(&earlier), true);
    journal(&env, scope, &rows, true);
    write(&repo.join(SETTINGS), bytes);
    rows.clear();
    let now = report(&env, &repo);
    assert_eq!(items(&now, "hooks"), pairs(&[]), "{now}");
}

#[test]
fn doctor_and_install_agree_on_what_a_real_install_wrote() {
    for user in [false, true] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        configured(&env, &repo);
        trust(&env, &repo);
        let (scope, at, flag) = if user {
            (&["--scope", "user"][..], "@user", " --scope user")
        } else {
            (&[][..], "", "")
        };
        let below = if user { &env.home } else { &repo };
        let ids: &[&str] = if user {
            &["fixture-toml", "fixture-json"]
        } else {
            &["agents-md", "fixture-toml", "fixture-json"]
        };
        applied(&env, &repo, scope);
        let now = report(&env, &repo);
        for id in ids {
            let id = format!("{id}{at}");
            assert_eq!(item(&now, "adapters", &id)["status"], "available", "{now}");
        }

        // An edited block: both keep it.
        let settings = below.join(SETTINGS);
        let installed = fs::read_to_string(&settings).unwrap();
        write(&settings, installed.replace("mcp = true", "mcp = false"));
        let now = report(&env, &repo);
        let id = format!("fixture-toml{at}:{SETTINGS}:core");
        let remedy = item(&now, "adapters", &id)["remedy"].as_str().unwrap();
        assert!(remedy.starts_with("remove the edited block"), "{now}");
        let (code, plan) = installs(&env, &repo, scope);
        assert_eq!(code, Some(3), "{plan}");
        assert_eq!(planned(&plan, SETTINGS)["user_modified"], true, "{plan}");
        write(&settings, installed);

        // A deleted file: both name `install`, which puts it back.
        let separate = below.join(SEPARATE);
        fs::remove_file(&separate).unwrap();
        let now = report(&env, &repo);
        let id = format!("fixture-json{at}");
        let found = item(&now, "adapters", &id);
        assert_eq!(found["status"], "missing", "{found}");
        let command_named = format!("blindhunk install --host fixture-json{flag}");
        assert_eq!(found["remedy"], command_named.as_str(), "{found}");
        let (_, plan) = installs(&env, &repo, scope);
        assert_eq!(
            planned(&plan, SEPARATE)["action"],
            "separate-file",
            "{plan}"
        );
        applied(
            &env,
            &repo,
            &[&["--host", "fixture-json"][..], scope].concat(),
        );
        let now = report(&env, &repo);
        assert_eq!(item(&now, "adapters", &id)["status"], "available", "{now}");

        // A killed install: both name the same repair.
        fs::remove_file(&separate).unwrap();
        let args = [&["install", "--yes"][..], scope].concat();
        let out = command(&env, &repo, &args)
            .env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "1")
            .output()
            .unwrap();
        assert_eq!(out.status.signal(), Some(6), "{out:?}");
        let repair = format!("blindhunk install repair{flag}");
        assert_eq!(text(&env, &repo).1, format!("next step: {repair}"));
        let (code, refused) = installs(&env, &repo, scope);
        assert_ne!(code, Some(0), "{refused}");
        assert!(
            refused.to_string().contains(&format!("{repair} --yes")),
            "{refused}"
        );
    }
}

/// The bytes without the region of `block`, or all of them when there is none.
fn without(bytes: &[u8], block: &str) -> Vec<u8> {
    let regions = blindhunk_cli::setup::block::markers(bytes, Format::Toml).unwrap();
    match regions.iter().find(|r| r.marker.block == block) {
        Some(found) => [&bytes[..found.lines.start], &bytes[found.lines.end..]].concat(),
        None => bytes.to_vec(),
    }
}

const NEARLY_TOO_LARGE: usize = (16 << 20) - 50;

/// One state of the host files of one scope, made below `base`; `false` where it cannot be made.
type State = (&'static str, fn(&Path, &mut Modes) -> bool);

fn settings(base: &Path) -> Vec<u8> {
    fs::read(base.join(SETTINGS)).unwrap_or_default()
}

fn append(base: &Path, bytes: Vec<u8>, more: &str) -> bool {
    write(&base.join(SETTINGS), [&bytes[..], more.as_bytes()].concat());
    true
}

/// The file without its blocks, when there are any.
fn bare(base: &Path, rel: &str, text: &str) -> bool {
    write(&base.join(rel), text);
    true
}

fn shut(path: PathBuf, mode: u32, modes: &mut Modes) -> bool {
    let was = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
    modes.0.push((path.clone(), was));
    set_mode(&path, mode);
    // As root nothing is shut.
    let probe = path.join("probe");
    !(path.is_dir() && fs::write(&probe, "").is_ok() && fs::remove_file(&probe).is_ok())
}

const STATES: &[State] = &[
    ("as installed", |_, _| true),
    ("no parse", |base, _| bare(base, SETTINGS, "a=\n")),
    ("user key", |base, _| {
        bare(base, SETTINGS, "blindhunk_mcp=1\n")
    }),
    ("hooks table", |base, _| bare(base, SETTINGS, "[hooks]\n")),
    ("core gone, version key", |base, _| {
        let found = settings(base);
        append(base, without(&found, "core"), "blindhunk_version=3\n")
    }),
    ("hooks gone, hooks table", |base, _| {
        let found = settings(base);
        append(base, without(&found, "hooks"), "[hooks]\n")
    }),
    ("core gone, no parse", |base, _| {
        let found = settings(base);
        append(base, without(&found, "core"), "a=\n")
    }),
    ("hooks gone, hooks number", |base, _| {
        let found = settings(base);
        append(base, without(&found, "hooks"), "[t]\nx=1\nx=2\n")
    }),
    ("core gone", |base, _| {
        let found = settings(base);
        append(base, without(&found, "core"), "")
    }),
    ("table above", |base, _| {
        let found = settings(base);
        append(base, [b"[t]\n".to_vec(), found].concat(), "")
    }),
    ("edited", |base, _| {
        let found = String::from_utf8(settings(base)).unwrap();
        bare(base, SETTINGS, &found.replace("mcp = true", "mcp = false"))
    }),
    ("newer block", |base, _| {
        let found = String::from_utf8(settings(base)).unwrap();
        bare(base, SETTINGS, &found.replace(":core v1", ":core v99"))
    }),
    ("unknown block", |base, _| {
        let more = render(Format::Toml, "fixture-toml", "x", 1, "x = 1\n", "\n");
        append(base, settings(base), &String::from_utf8(more).unwrap())
    }),
    ("block twice", |base, _| {
        let found = settings(base);
        append(base, [found.clone(), found].concat(), "")
    }),
    ("no last line end", |base, _| {
        let mut found = settings(base);
        found.pop();
        append(base, found, "")
    }),
    ("broken marker", |base, _| {
        append(
            base,
            settings(base),
            "# <<< blindhunk:fixture-toml:zz <<<\n",
        )
    }),
    ("utf-16", |base, _| {
        let wide: Vec<u8> = settings(base).iter().flat_map(|&b| [b, 0]).collect();
        append(base, wide, "")
    }),
    ("files gone", |base, _| {
        for rel in [SETTINGS, SEPARATE] {
            let _ = fs::remove_file(base.join(rel));
        }
        true
    }),
    ("files empty", |base, _| {
        bare(base, SETTINGS, "") && bare(base, SEPARATE, "")
    }),
    ("separate edited", |base, _| bare(base, SEPARATE, "{}\n")),
    ("settings is a directory", |base, _| {
        let _ = fs::remove_file(base.join(SETTINGS));
        fs::create_dir_all(base.join(SETTINGS)).unwrap();
        true
    }),
    ("hard link", |base, _| {
        bare(base, SETTINGS, "");
        fs::hard_link(base.join(SETTINGS), base.join("again.toml")).is_ok()
    }),
    ("read only", |base, modes| {
        bare(base, SETTINGS, "");
        shut(base.join(SETTINGS), 0o444, modes)
    }),
    ("directory shut, blocks gone", |base, modes| {
        bare(base, SETTINGS, "");
        let _ = fs::remove_file(base.join(SEPARATE));
        shut(base.join(".fixturehost"), 0o500, modes)
    }),
    ("root shut", |base, modes| {
        let _ = fs::remove_file(base.join("AGENTS.md"));
        let _ = fs::remove_dir_all(base.join(".fixturehost"));
        shut(base.to_owned(), 0o555, modes)
    }),
    ("nearly too large", |base, _| {
        let text = format!("#{}\n", "x".repeat(NEARLY_TOO_LARGE));
        bare(base, "AGENTS.md", &text) && bare(base, SETTINGS, &text)
    }),
    ("agents link", |base, _| {
        let _ = fs::remove_file(base.join("AGENTS.md"));
        symlink("elsewhere.md", base.join("AGENTS.md")).is_ok()
    }),
];

/// Whether a remedy or next step is a plain `install` command, which has to work as it is.
fn plain_install(command: &str) -> bool {
    command.starts_with("blindhunk install --") || command == "blindhunk install"
}

/// Where `doctor` names an `install` that the preview refuses, and how often it named one.
fn disagreements(user: bool, installed: bool) -> (Vec<String>, usize) {
    let mut wrong = Vec::new();
    let mut named_at_all = 0;
    for (state, make) in STATES {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        configured(&env, &repo);
        trust(&env, &repo);
        let (scope, at): (&[&str], &str) = if user {
            (&["--scope", "user"], "@user")
        } else {
            (&[], "")
        };
        if installed {
            applied(&env, &repo, scope);
        } else if *state == "as installed" {
            continue;
        }
        let base = if user { &env.home } else { &repo };
        fs::create_dir_all(base.join(".fixturehost")).unwrap();
        if !installed && !base.join(SETTINGS).exists() {
            write(&base.join(SETTINGS), "a = 1\n");
        }
        // The states read the file that they change.
        let mut modes = Modes(Vec::new());
        if !make(base, &mut modes) {
            not_run(state);
            continue;
        }
        let now = report(&env, &repo);
        let next = text(&env, &repo).1;
        let label = format!("{state}, installed {installed}, user {user}");
        let ids: &[&str] = if user {
            &["fixture-toml", "fixture-json"]
        } else {
            &["agents-md", "fixture-toml", "fixture-json"]
        };
        for id in ids {
            let own = format!("{id}{at}");
            let named: Vec<&str> = domain(&now, "adapters")["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|i| {
                    let found = i["id"].as_str().unwrap();
                    found == own || found.starts_with(&format!("{own}:"))
                })
                .filter_map(|i| i["remedy"].as_str())
                .filter(|remedy| plain_install(remedy))
                .collect();
            let args = [&["--host", id][..], scope].concat();
            let (code, answer) = installs(&env, &repo, &args);
            let refused = domain(&now, "adapters")["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| {
                    let found = i["id"].as_str().unwrap();
                    (found == own || found.starts_with(&format!("{own}:")))
                        && i["detail"].to_string().contains("`install` refuses it")
                });
            if refused && code == Some(0) {
                wrong.push(format!(
                    "{label}: {id}: refusal told, and the preview exits 0"
                ));
            }
            named_at_all += named.len();
            if !named.is_empty() && code != Some(0) {
                wrong.push(format!("{label}: {id}: {named:?}; {}", answer["message"]));
            }
        }
        let next = next.trim_start_matches("next step: ");
        if !user && plain_install(next) {
            let (code, answer) = installs(&env, &repo, &[]);
            if code != Some(0) {
                wrong.push(format!("{label}: next step {next}; {}", answer["message"]));
            }
        }
    }
    (wrong, named_at_all)
}

#[test]
fn doctor_names_install_only_where_the_preview_exits_zero() {
    assert_eq!(STATES.len(), 27);
    let found = std::thread::scope(|threads| {
        [(false, false), (false, true), (true, false), (true, true)]
            .map(|(user, installed)| threads.spawn(move || disagreements(user, installed)))
            .map(|one| one.join().unwrap())
    });
    let named: usize = found.iter().map(|(_, named)| named).sum();
    let wrong: Vec<String> = found.into_iter().flat_map(|(wrong, _)| wrong).collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // 65 as a user; as root the states that shut a file or a directory are left out.
    assert!(named >= 63, "only {named} remedies name `install`");
}

#[test]
fn install_is_not_named_for_a_home_that_is_not_there() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    applied(&env, &repo, &["--scope", "user"]);
    fs::rename(&env.home, base(&env).join("gone")).unwrap();
    let now = report(&env, &repo);
    for item in domain(&now, "adapters")["items"].as_array().unwrap() {
        let remedy = item["remedy"].as_str().unwrap_or_default();
        let user = item["id"].as_str().unwrap().contains("@user");
        assert!(!(user && plain_install(remedy)), "{item}");
    }
    let found = item(&now, "adapters", "fixture-toml@user");
    assert_eq!(
        found["remedy"], "set HOME to a directory, then rerun blindhunk doctor",
        "{now}"
    );
    let found = detail(&now, "adapters", "fixture-toml@user");
    assert!(found.contains("cannot resolve"), "{now}");
}

#[test]
fn a_host_directory_with_its_own_repository_is_part_of_this_checkout() {
    for user in [false, true] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let base = if user { &env.home } else { &repo };
        fs::create_dir_all(base.join(".fixturehost")).unwrap();
        git(&env, &base.join(".fixturehost"), &["init", "-q"]);
        let (at, flag) = if user {
            ("@user", " --scope user")
        } else {
            ("", "")
        };
        let mut args = vec!["install", "--host", "fixture-toml", "--yes"];
        args.extend(user.then_some("--scope"));
        args.extend(user.then_some("user"));
        let out = command(&env, &repo, &args)
            .env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "1")
            .output()
            .unwrap();
        assert_eq!(out.status.signal(), Some(6), "{out:?}");
        let now = report(&env, &repo);
        let repair = format!("blindhunk install repair{flag} (or blindhunk doctor --fix --yes)");
        let found = item(&now, "adapters", &format!("fixture-toml{at}"));
        assert_eq!(
            (&found["reason"], &found["remedy"]),
            (&json!("recovery_pending"), &json!(repair)),
            "{now}"
        );
        let next = format!("next step: blindhunk install repair{flag}");
        assert_eq!(text(&env, &repo).1, next);
    }
}

#[test]
fn a_nested_repository_is_part_of_the_checkout_and_a_linked_worktree_is_not() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    git(&env, &repo, &["worktree", "add", "-q", "wt"]);
    fs::create_dir(repo.join("nested")).unwrap();
    git(&env, &repo.join("nested"), &["init", "-q"]);
    let held = render(Format::Toml, "later", "core", 1, "a = 1\n", "\n");
    for dir in ["wt", "nested"] {
        write(&repo.join(dir).join("later.toml"), &held);
    }
    let rows = ["wt", "nested"].map(|dir| FileRow {
        adapter: "later".to_owned(),
        adapter_version: 1,
        block: "core".to_owned(),
        path: repo
            .join(dir)
            .join("later.toml")
            .to_str()
            .unwrap()
            .to_owned(),
        mode: 0o644,
        pre_digest: None,
        post_digest: None,
        prev_region: None,
        new_region: Some(held.clone()),
        created: false,
        temp: None,
    });
    journal(&env, SetupScope::Project(&project_id(&repo)), &rows, true);
    let now = report(&env, &repo);
    let found = item(&now, "adapters", "later");
    assert_eq!(
        found["path"],
        repo.join("nested/later.toml").to_str().unwrap(),
        "{now}"
    );
    assert!(!domain(&now, "adapters").to_string().contains("wt/later"));
}

#[test]
fn a_project_that_is_home_reads_both_journals() {
    for case in ["lost table", "lost log", "unfinished"] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let home = [("HOME", repo.to_str().unwrap())];
        let args = [
            "install",
            "--scope",
            "user",
            "--host",
            "fixture-toml",
            "--yes",
        ];
        let mut cmd = command(&env, &repo, &args);
        cmd.envs(home);
        if case == "unfinished" {
            cmd.env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "1");
        }
        cmd.output().unwrap();
        let user = location(&env).data.join("user");
        match case {
            "lost table" => sql(&user.join("setup.sqlite"), "DROP TABLE files"),
            "lost log" => {
                fs::remove_file(user.join("setup.sqlite")).unwrap();
                write(&user.join("setup.sqlite-wal"), "left over");
            }
            _ => {}
        }
        let now = report_with(&env, &repo, &home);
        let [own, other] = ["fixture-toml@user", "fixture-toml"].map(|id| {
            let found = item(&now, "adapters", id);
            (
                found["determined"].clone(),
                found["remedy"].clone(),
                found["reason"].clone(),
            )
        });
        assert_eq!(own.1, other.1, "{case}: {now}");
        if case == "unfinished" {
            assert_eq!(own.1, REPAIR_USER, "{now}");
        } else {
            assert_eq!(
                (&own.0, &other.0),
                (&json!(false), &json!(false)),
                "{case}: {now}"
            );
            assert_ne!(other.2, "no_journal", "{case}: {now}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_project_that_is_home_follows_no_link_and_reads_no_undeclared_file() {
    let env = Env::new();
    git(&env, &env.home, &["init", "-q"]);
    write(&env.home.join(".ssh/settings.toml"), "a = 1\n");
    symlink(".ssh", env.home.join(".fixturehost")).unwrap();
    let held = render(Format::Toml, "later", "core", 1, "a = 1\n", "\n");
    write(&env.home.join("later.toml"), &held);
    let row = FileRow {
        adapter: "later".to_owned(),
        adapter_version: 1,
        block: "core".to_owned(),
        path: env.home.join("later.toml").to_str().unwrap().to_owned(),
        mode: 0o644,
        pre_digest: None,
        post_digest: None,
        prev_region: None,
        new_region: Some(held),
        created: false,
        temp: None,
    };
    for scope in [
        SetupScope::User,
        SetupScope::Project(&project_id(&env.home)),
    ] {
        journal(&env, scope, std::slice::from_ref(&row), true);
    }
    let mut now = Value::Null;
    let seen = opened(&env.home, || now = report(&env, &env.home));
    for rel in [".ssh/settings.toml", "later.toml"] {
        assert!(!seen.contains(&env.home.join(rel)), "{rel}: {seen:?}");
    }
    let look = format!(
        "look at {} by hand; doctor follows no link below HOME",
        env.home.join(SETTINGS).display()
    );
    for id in ["fixture-toml", "fixture-toml@user"] {
        assert_eq!(item(&now, "adapters", id)["remedy"], look.as_str(), "{now}");
    }
    for id in ["later", "later@user"] {
        let found = item(&now, "adapters", id);
        assert_eq!(found["remedy"], "upgrade blindhunk", "{now}");
    }
}

#[test]
fn a_block_of_the_newest_version_is_never_an_older_one() {
    // The project is the home: v1 in one scope, then v2 in the other.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&repo.join(".blindhunk.toml"), "schema_version = 1\n");
    write(
        &repo.join(TRUST),
        json!({"trusted_projects": [repo]}).to_string(),
    );
    let mut vars = vec![("HOME", repo.to_str().unwrap())];
    let run_with = |vars: &[(&str, &str)], args: &[&str]| {
        let mut cmd = command(&env, &repo, args);
        let out = cmd.envs(vars.iter().copied()).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
    };
    let hosts = ["install", "--host", "fixture-toml,fixture-json", "--yes"];
    run_with(&vars, &hosts);
    fs::remove_file(repo.join(SETTINGS)).unwrap();
    fs::remove_file(repo.join(SEPARATE)).unwrap();
    vars.push(("BLINDHUNK_TEST_ADAPTER_VERSION", "2"));
    run_with(&vars, &[&hosts[..], &["--scope", "user"]].concat());
    let now = report_with(&env, &repo, &vars);
    for id in ["fixture-toml", "fixture-json", "fixture-toml@user"] {
        assert_eq!(item(&now, "adapters", id)["status"], "available", "{now}");
    }

    // v1, then v2, then the v1 files again, read by the v1 build.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    trust(&env, &repo);
    let ids = ["agents-md", "fixture-toml", "fixture-json"];
    let files = ["AGENTS.md", SETTINGS, SEPARATE];
    let original = fs::read(repo.join("AGENTS.md")).unwrap();
    let hosts = ["--host", "agents-md,fixture-toml,fixture-json"];
    applied(&env, &repo, &hosts);
    let first = files.map(|rel| fs::read(repo.join(rel)).unwrap());
    write(&repo.join("AGENTS.md"), original);
    fs::remove_file(repo.join(SETTINGS)).unwrap();
    fs::remove_file(repo.join(SEPARATE)).unwrap();
    let out = command(&env, &repo, &[&["install", "--yes"][..], &hosts].concat())
        .env("BLINDHUNK_TEST_ADAPTER_VERSION", "2")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    for (rel, bytes) in files.iter().zip(&first) {
        write(&repo.join(rel), bytes);
    }
    let now = report(&env, &repo);
    for id in ids {
        assert_eq!(item(&now, "adapters", id)["status"], "available", "{now}");
    }

    // Another text of this same version, which a later install replaced, is not an older one.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let id = project_id(&repo);
    let rows = put(&repo, "fixture-toml");
    let (bytes, region) = with_body(b"", "core", "x = 1\n");
    let mut was = rows[0].clone();
    was.new_region = Some(region);
    journal(&env, SetupScope::Project(&id), &[was], true);
    journal(&env, SetupScope::Project(&id), &rows, true);
    write(&repo.join(SETTINGS), bytes);
    let now = report(&env, &repo);
    let core = format!("fixture-toml:{SETTINGS}:core");
    let found = detail(&now, "adapters", &core);
    assert!(found.contains("differs from the one"), "{now}");
}

#[test]
fn a_block_of_an_unknown_name_never_hides_a_missing_own_block() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    let forged = render(Format::Markdown, "agents-md", "x", 2, "text\n", "\n");
    let mut bytes = fs::read(repo.join("AGENTS.md")).unwrap();
    bytes.push(b'\n');
    bytes.extend(forged);
    write(&repo.join("AGENTS.md"), bytes);
    let now = report(&env, &repo);
    let own = item(&now, "adapters", "agents-md:AGENTS.md");
    assert_eq!(
        (&own["status"], &own["remedy"]),
        (
            &json!("missing"),
            &json!("blindhunk install --host agents-md")
        ),
        "{now}"
    );
    assert_eq!(text(&env, &repo).1, "next step: blindhunk install");
}

#[test]
fn while_the_project_journal_cannot_be_read_no_item_names_install() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    applied(&env, &repo, &[]);
    applied(&env, &repo, &["--scope", "user"]);
    // An edited block, and a missing one in the user scope.
    let agents = repo.join("AGENTS.md");
    let body = fs::read_to_string(&agents).unwrap();
    write(&agents, body.replace("what is ready", "what is left"));
    let user = env.home.join(SETTINGS);
    write(&user, without(&fs::read(&user).unwrap(), "hooks"));
    let db = location(&env)
        .data
        .join("roots")
        .join(project_id(&repo))
        .join("setup.sqlite");
    sql(&db, "DROP TABLE files");
    let now = report(&env, &repo);
    let items = domain(&now, "adapters")["items"].as_array().unwrap();
    for item in items {
        let remedy = item["remedy"].as_str().unwrap_or_default();
        assert!(!remedy.contains("blindhunk install"), "{item}");
    }
}

#[test]
fn a_trust_file_behind_a_link_is_looked_at_by_hand() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    applied(&env, &repo, &["--host", "fixture-toml"]);
    fs::create_dir_all(env.home.join("dot/fh")).unwrap();
    symlink("dot/fh", env.home.join(".fixturehost")).unwrap();
    trust(&env, &repo);
    let now = report(&env, &repo);
    let remedy = format!(
        "look at {} by hand; doctor follows no link below HOME",
        env.home.join(TRUST).display()
    );
    let found = item(&now, "adapters", "fixture-toml");
    assert_eq!(found["remedy"], remedy.as_str(), "{now}");
}

#[test]
fn each_journaled_file_is_read_once() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&repo.join("later.toml"), "a = 1\n");
    let rows = ["later", "other", "third"].map(|adapter| FileRow {
        adapter: adapter.to_owned(),
        adapter_version: 1,
        block: "core".to_owned(),
        path: repo.join("later.toml").to_str().unwrap().to_owned(),
        mode: 0o644,
        pre_digest: None,
        post_digest: None,
        prev_region: None,
        new_region: Some(b"x".to_vec()),
        created: false,
        temp: None,
    });
    journal(&env, SetupScope::Project(&project_id(&repo)), &rows, true);
    #[cfg(target_os = "linux")]
    {
        let seen = opens(&repo, || drop(report(&env, &repo)));
        let file = repo.join("later.toml");
        assert_eq!(seen.iter().filter(|at| **at == file).count(), 1, "{seen:?}");
    }
}

/// test-analyst 1: an unfinished install of one scope leaves the remedies of the other.
#[test]
fn an_unfinished_project_install_leaves_the_user_remedies() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    applied(&env, &repo, &["--scope", "user"]);
    let user = env.home.join(SETTINGS);
    let body = fs::read_to_string(&user).unwrap();
    write(&user, body.replace("mcp = true", "mcp = false"));
    let out = command(&env, &repo, &["install", "--yes"])
        .env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(6), "{out:?}");
    let now = report(&env, &repo);
    let id = "fixture-toml@user:.fixturehost/settings.toml:core";
    let remedy = item(&now, "adapters", id)["remedy"].as_str().unwrap();
    assert!(remedy.starts_with("remove the edited block"), "{now}");

    // test-analyst 3: a lost log comes before that repair.
    let dir = location(&env).data.join("user");
    fs::remove_file(dir.join("setup.sqlite")).unwrap();
    let log = dir.join("setup.sqlite-wal");
    write(&log, "left over");
    // The repair is not offered; the log's remedy is prose and stands in its items only.
    let all = text(&env, &repo).0;
    assert!(all.contains(&remedy_of(&log)), "{all}");
    assert!(!all.contains("next step:"), "{all}");
}

/// test-analyst 4: what `install` refuses for a layer or a newer sibling block.
#[test]
fn a_refusal_of_a_layer_or_of_a_newer_sibling_is_not_hidden() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    let user = env.blindhunk_home.join("config/config.toml");
    write(&user, "schema_version = 1\n");
    set_mode(&user, 0o000);
    if fs::read(&user).is_err() {
        let now = report(&env, &repo);
        assert_eq!(
            item(&now, "adapters", "agents-md")["remedy"],
            "fix the item `user` first, then run blindhunk install --host agents-md",
            "{now}"
        );
        assert_ne!(installs(&env, &repo, &["--host", "agents-md"]).0, Some(0));
    } else {
        not_run("a 0000 file is readable");
    }
    set_mode(&user, 0o600);

    applied(&env, &repo, &["--host", "fixture-toml"]);
    let found = String::from_utf8(settings(&repo)).unwrap();
    let newer = found.replace(":core v1", ":core v99");
    write(&repo.join(SETTINGS), without(newer.as_bytes(), "hooks"));
    let now = report(&env, &repo);
    let [core, hooks] = ["core", "hooks"].map(|block| {
        let id = format!("fixture-toml:{SETTINGS}:{block}");
        item(&now, "adapters", &id)["remedy"].clone()
    });
    assert_eq!(core, hooks, "{now}");
}

/// test-analyst 5: two refusals that only the journal knows.
#[test]
fn a_journal_that_install_cannot_use_is_not_passed_over() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    let db = location(&env)
        .data
        .join("roots")
        .join(project_id(&repo))
        .join("setup.sqlite");
    sql(&db, "DROP TABLE files; DROP TABLE transactions");
    assert_eq!(
        item(&report(&env, &repo), "policy", "repo")["status"],
        "available"
    );
    assert_ne!(installs(&env, &repo, &[]).0, Some(0));
    let next = text(&env, &repo).1;
    assert!(!next.starts_with("next step: blindhunk install"), "{next}");

    fs::remove_file(&db).unwrap();
    let log = db.with_file_name("setup.sqlite-wal");
    write(&log, "left over");
    let core = &registry::get("fixture-toml").unwrap().targets[0].blocks[0];
    let one = insert(b"", Format::Toml, "fixture-toml", core.id, 1, core.body);
    write(&env.home.join(SETTINGS), one.unwrap().bytes);
    let now = report(&env, &repo);
    let id = format!("fixture-toml@user:{SETTINGS}:hooks");
    assert_eq!(
        item(&now, "adapters", &id)["remedy"],
        remedy_of(&log),
        "{now}"
    );
}

/// test-analyst 6, 7 and 9: the scope of an update, the file of a hook's row, a UTF-16 marker.
#[test]
fn the_scope_the_file_and_the_encoding_of_a_row_count() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    let user = ["--host", "fixture-toml", "--scope", "user"];
    applied(&env, &repo, &user);
    let first = fs::read(env.home.join(SETTINGS)).unwrap();
    fs::remove_file(env.home.join(SETTINGS)).unwrap();
    let v2 = [("BLINDHUNK_TEST_ADAPTER_VERSION", "2")];
    let args = [&["install", "--yes"][..], &user].concat();
    let out = command(&env, &repo, &args).envs(v2).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    write(&env.home.join(SETTINGS), first);
    let now = report_with(&env, &repo, &v2);
    assert_eq!(
        item(&now, "adapters", "fixture-toml@user")["remedy"],
        "blindhunk install update --scope user",
        "{now}"
    );

    // A body journaled for the file of another work tree is not this file's own.
    let body = "[[hooks]]\nevent = \"pre_tool\"\ncommand = \"elsewhere\"\n";
    let (bytes, region) = with_body(b"", "hooks", body);
    let mut row = put(&base(&env).join("spare"), "fixture-toml")[1].clone();
    row.new_region = Some(region);
    journal(
        &env,
        SetupScope::Project(&project_id(&repo)),
        &[row.clone()],
        true,
    );
    write(&repo.join(SETTINGS), bytes);
    let now = report(&env, &repo);
    let conflicts = domain(&now, "hooks").to_string();
    assert!(conflicts.contains("hook-conflict:"), "{now}");

    // An adapter of another build, whose file was written as UTF-16.
    row.adapter = "later".to_owned();
    row.path = repo.join("later.toml").to_str().unwrap().to_owned();
    row.block = "core".to_owned();
    journal(&env, SetupScope::Project(&project_id(&repo)), &[row], true);
    let held = render(Format::Toml, "later", "core", 1, "a = 1\n", "\n");
    let wide: Vec<u8> = held.iter().flat_map(|&b| [b, 0]).collect();
    write(&repo.join("later.toml"), wide);
    let now = report(&env, &repo);
    assert_eq!(
        item(&now, "adapters", "later")["status"],
        "incompatible",
        "{now}"
    );
}

/// The plain `install` commands that remedies and the next step name, and that the preview
/// refuses; `vars` is the environment of both.
fn named_and_refused(env: &Env, repo: &Path, vars: &[(&str, &str)]) -> Vec<String> {
    let now = report_with(env, repo, vars);
    let mut cmd = command(env, repo, &["doctor"]);
    let out = cmd.envs(vars.iter().copied()).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let next = text
        .lines()
        .last()
        .unwrap()
        .trim_start_matches("next step: ");
    let items = domain(&now, "adapters")["items"].as_array().unwrap();
    let remedies = items.iter().filter_map(|i| i["remedy"].as_str());
    let named = remedies.chain([next]).filter(|r| plain_install(r));
    let refused = |command: &&str| {
        let args: Vec<&str> = command.split_whitespace().skip(1).collect();
        let mut cmd = self::command(env, repo, &[&args[..], &["--json"]].concat());
        cmd.envs(vars.iter().copied())
            .output()
            .unwrap()
            .status
            .code()
            != Some(0)
    };
    named.filter(refused).map(str::to_owned).collect()
}

fn exit_of(env: &Env, repo: &Path, vars: &[(&str, &str)], args: &[&str]) -> Option<i32> {
    let mut cmd = command(env, repo, args);
    cmd.envs(vars.iter().copied())
        .output()
        .unwrap()
        .status
        .code()
}

#[test]
fn a_project_that_is_a_home_with_a_git_file_names_no_refused_install() {
    for case in ["read only", "hard link"] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        // Beside the git directory, the `git` of the test would count as part of the repository.
        let elsewhere = base(&env).join("apart/gitdir");
        fs::create_dir(base(&env).join("apart")).unwrap();
        let separate = [
            "init",
            "-q",
            "--separate-git-dir",
            elsewhere.to_str().unwrap(),
        ];
        git(&env, &repo, &separate);
        assert!(repo.join(".git").is_file());
        let agents = repo.join("AGENTS.md");
        let mut modes = Modes(Vec::new());
        match case {
            "read only" => {
                modes.0.push((agents.clone(), 0o644));
                set_mode(&agents, 0o444);
            }
            _ => fs::hard_link(&agents, repo.join("again.md")).unwrap(),
        }
        let home = [("HOME", repo.to_str().unwrap())];
        let preview = ["install", "--host", "agents-md", "--json"];
        assert_eq!(exit_of(&env, &repo, &home, &preview), Some(3), "{case}");
        let wrong = named_and_refused(&env, &repo, &home);
        assert!(wrong.is_empty(), "{case}: {wrong:?}");
        let found = detail(&report_with(&env, &repo, &home), "adapters", "agents-md");
        assert!(found.contains("`install` refuses it"), "{case}: {found}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_home_with_a_git_file_is_asked_without_reading_it() {
    for case in ["no parse", "user key", "hard link", "gone, directory shut"] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let elsewhere = base(&env).join("gitdir");
        let separate = [
            "init",
            "-q",
            "--separate-git-dir",
            elsewhere.to_str().unwrap(),
        ];
        git(&env, &env.home, &separate);
        let dot_git = env.home.join(".git");
        assert!(dot_git.is_file());
        applied(&env, &repo, &["--host", "fixture-toml", "--scope", "user"]);
        let settings = env.home.join(SETTINGS);
        let mut modes = Modes(Vec::new());
        match case {
            "no parse" => write(&settings, "a=\n"),
            "user key" => write(&settings, "blindhunk_mcp=1\n"),
            "hard link" => {
                // Without the blocks, or there would be nothing to name `install` for.
                write(&settings, "x = 1\n");
                fs::hard_link(&settings, env.home.join("again.toml")).unwrap();
            }
            _ => {
                fs::remove_file(&settings).unwrap();
                let dir = env.home.join(".fixturehost");
                modes.0.push((dir.clone(), 0o755));
                set_mode(&dir, 0o555);
                if fs::write(dir.join("probe"), "").is_ok() {
                    not_run("a directory of mode 0555 is writable (root?)");
                    continue;
                }
            }
        }
        let preview = [
            "install",
            "--host",
            "fixture-toml",
            "--scope",
            "user",
            "--json",
        ];
        assert_eq!(exit_of(&env, &repo, &[], &preview), Some(3), "{case}");
        let mut now = Value::Null;
        let seen = opened(&env.home, || now = report(&env, &repo));
        assert!(!seen.contains(&dot_git), "{case}: {seen:?}");
        let wrong = named_and_refused(&env, &repo, &[]);
        assert!(wrong.is_empty(), "{case}: {wrong:?}");
        let found = detail(&now, "adapters", "fixture-toml@user");
        assert!(found.contains("`install` refuses it"), "{case}: {now}");
    }
}

#[test]
fn a_refused_directory_is_named_by_the_remedy() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    fs::remove_file(repo.join("AGENTS.md")).unwrap();
    let _modes = Modes(vec![(repo.clone(), 0o755)]);
    set_mode(&repo, 0o555);
    if fs::write(repo.join("probe"), "").is_ok() {
        return not_run("a directory of mode 0555 is writable (root?)");
    }
    let now = report(&env, &repo);
    let remedy = format!(
        "change {} as the detail says, then rerun blindhunk doctor",
        repo.display()
    );
    assert_eq!(
        item(&now, "adapters", "agents-md")["remedy"],
        remedy,
        "{now}"
    );
}

#[test]
fn a_pending_row_of_the_other_scope_of_a_home_is_told_as_unfinished() {
    for first_user in [false, true] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let home = [("HOME", repo.to_str().unwrap())];
        let (one, two) = if first_user {
            (["--scope", "user"], ["--scope", "project"])
        } else {
            (["--scope", "project"], ["--scope", "user"])
        };
        for (host, scope) in [("fixture-toml", one), ("fixture-json", two)] {
            let args = [&["install", "--yes", "--host", host][..], &scope].concat();
            let out = command(&env, &repo, &args)
                .envs(home)
                .env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "1")
                .output()
                .unwrap();
            assert_eq!(out.status.signal(), Some(6), "{out:?}");
        }
        let now = report_with(&env, &repo, &home);
        for id in [
            "fixture-toml",
            "fixture-toml@user",
            "fixture-json",
            "fixture-json@user",
        ] {
            let found = item(&now, "adapters", id);
            assert_eq!(
                found["reason"], "recovery_pending",
                "{first_user} {id}: {now}"
            );
            // Each scope keeps the command of its own repair.
            let remedy = if id.ends_with("@user") {
                REPAIR_USER
            } else {
                REPAIR
            };
            assert_eq!(found["remedy"], remedy, "{first_user} {id}: {now}");
            // The other scope is installing it: it is neither unrecorded nor from elsewhere.
            let why = found["detail"].as_str().unwrap();
            assert!(why.contains("an install is unfinished"), "{id}: {now}");
            for claim in ["no journal row", "installed elsewhere"] {
                assert!(!why.contains(claim), "{first_user} {id}: {claim}: {why}");
            }
        }
    }
}

#[test]
fn a_file_of_a_home_without_a_pending_row_is_not_told_as_unfinished() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let home = [("HOME", repo.to_str().unwrap())];
    write(&repo.join(SEPARATE), "{}\n");
    let args = ["install", "--yes", "--host", "fixture-toml"];
    let out = command(&env, &repo, &args)
        .envs(home)
        .env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(6), "{out:?}");
    let now = report_with(&env, &repo, &home);
    let found = item(&now, "adapters", "fixture-json@user");
    let said = found["detail"].as_str().unwrap();
    assert!(said.contains("holds other content"), "{now}");
    assert_eq!(found["reason"], Value::Null, "{now}");
}

/// DEC-054 (3): a journal row of an install below the home, for another home.
#[test]
fn an_unfinished_install_of_a_home_below_this_one_is_not_this_homes() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let inner = env.home.join("inner");
    fs::create_dir(&inner).unwrap();
    let args = [
        "install",
        "--scope",
        "user",
        "--host",
        "fixture-toml",
        "--yes",
    ];
    let out = command(&env, &repo, &args)
        .env("HOME", &inner)
        .env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(6), "{out:?}");
    let now = report(&env, &repo);
    let found = item(&now, "adapters", "/unfinished-install@user");
    // The plain command reverts the rows below their own root from here (DEC-055).
    assert_eq!(found["remedy"], REPAIR_USER, "{now}");
    let repaired = ["install", "repair", "--scope", "user", "--yes"];
    let out = command(&env, &repo, &repaired).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(!inner.join(SETTINGS).exists(), "{out:?}");
    let now = report(&env, &repo);
    let left = now.to_string();
    assert!(!left.contains("unfinished-install"), "{left}");
}

/// DEC-054 (1) and (7): `install update` is one of the commands that are held back.
#[test]
fn an_update_is_held_back_like_an_install() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configured(&env, &repo);
    let user = ["--host", "fixture-toml", "--scope", "user"];
    applied(&env, &repo, &user);
    let first = fs::read(env.home.join(SETTINGS)).unwrap();
    fs::remove_file(env.home.join(SETTINGS)).unwrap();
    let v2 = [("BLINDHUNK_TEST_ADAPTER_VERSION", "2")];
    let args = [&["install", "--yes"][..], &user].concat();
    assert_eq!(exit_of(&env, &repo, &v2, &args), Some(0));
    write(&env.home.join(SETTINGS), first);
    write(
        &env.blindhunk_home.join("config/config.toml"),
        "nonsense =\n",
    );
    let now = report_with(&env, &repo, &v2);
    assert_eq!(
        item(&now, "adapters", "fixture-toml@user")["remedy"],
        "fix the item `user` first, then run blindhunk install update --scope user",
        "{now}"
    );
    let db = location(&env)
        .data
        .join("roots")
        .join(project_id(&repo))
        .join("setup.sqlite");
    sql(&db, "DROP TABLE transactions");
    let now = report_with(&env, &repo, &v2);
    let items = domain(&now, "adapters")["items"].as_array().unwrap();
    for item in items {
        let remedy = item["remedy"].as_str().unwrap_or_default();
        assert!(!remedy.contains("blindhunk install"), "{now}");
    }
}

/// DEC-054 (4), PROH-002: below the home no `.git` is looked into.
#[cfg(target_os = "linux")]
#[test]
fn a_git_file_below_the_home_is_not_opened_for_a_journal_row() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let held = render(Format::Toml, "later", "core", 1, "a = 1\n", "\n");
    write(&env.home.join("sub/later.toml"), &held);
    let dot_git = env.home.join("sub/.git");
    write(&dot_git, "gitdir: elsewhere\n");
    let row = FileRow {
        adapter: "later".to_owned(),
        adapter_version: 1,
        block: "core".to_owned(),
        path: env.home.join("sub/later.toml").to_str().unwrap().to_owned(),
        mode: 0o644,
        pre_digest: None,
        post_digest: None,
        prev_region: None,
        new_region: Some(held),
        created: false,
        temp: None,
    };
    journal(&env, SetupScope::User, &[row], true);
    let mut now = Value::Null;
    let seen = opened(&env.home, || now = report(&env, &repo));
    assert!(!seen.contains(&dot_git), "{seen:?}");
    assert_eq!(
        item(&now, "adapters", "later@user")["status"],
        "incompatible"
    );
}

/// The committed row of a separate file whose bytes were `bytes`.
fn separate_row(dir: &Path, bytes: &[u8]) -> FileRow {
    FileRow {
        adapter: "fixture-json".to_owned(),
        adapter_version: 1,
        block: String::new(),
        path: dir.join(SEPARATE).to_str().unwrap().to_owned(),
        mode: 0o644,
        pre_digest: None,
        post_digest: Some(file_digest(bytes)),
        prev_region: None,
        new_region: None,
        created: true,
        temp: None,
    }
}

/// DEC-054 (4): the row of the own scope is asked before the other's.
#[test]
fn the_own_row_of_a_home_comes_before_the_other_scopes() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&repo.join(SEPARATE), "{}\n");
    write(
        &repo.join(TRUST),
        json!({"trusted_projects": [repo]}).to_string(),
    );
    let id = project_id(&repo);
    let own = separate_row(&repo, b"{}\n");
    journal(&env, SetupScope::Project(&id), &[own], true);
    let other = separate_row(&repo, b"other\n");
    journal(&env, SetupScope::User, &[other], true);
    let now = report_with(&env, &repo, &[("HOME", repo.to_str().unwrap())]);
    assert_eq!(
        item(&now, "adapters", "fixture-json")["status"],
        "available",
        "{now}"
    );
    assert_ne!(
        item(&now, "adapters", "fixture-json@user")["status"],
        "available",
        "{now}"
    );
}

/// DEC-054 (5): other text of this same version is not an older version.
#[test]
fn a_separate_file_of_the_same_version_is_never_an_older_one() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let id = project_id(&repo);
    let was: &[u8] = b"{\"old\": 1}\n";
    for bytes in [was, b"{}\n"] {
        let row = separate_row(&repo, bytes);
        journal(&env, SetupScope::Project(&id), &[row], true);
    }
    write(&repo.join(SEPARATE), was);
    let now = report(&env, &repo);
    let found = detail(&now, "adapters", "fixture-json");
    assert!(found.contains("holds other content"), "{now}");
}

/// The `install update` and `install repair` commands that the remedies of a report name.
fn named(report: &Value) -> BTreeSet<Vec<&str>> {
    let domains = report["domains"].as_array().unwrap();
    let items = domains.iter().flat_map(|d| d["items"].as_array().unwrap());
    let remedies = items.filter_map(|item| item["remedy"].as_str());
    remedies
        .flat_map(|remedy| {
            remedy
                .match_indices("blindhunk install ")
                .filter_map(|(at, _)| {
                    let mut words = remedy[at..].split_whitespace().skip(1).take(4);
                    let mut args = vec![words.next()?, words.next()?];
                    let command = args[1].trim_end_matches([',', ';', '`']);
                    args[1] = command;
                    if !["update", "repair"].contains(&command) {
                        return None;
                    }
                    if words.next() == Some("--scope") {
                        args.extend(["--scope", words.next()?.trim_end_matches([',', ';'])]);
                    }
                    Some(args)
                })
        })
        .collect()
}

fn installed(env: &Env, repo: &Path, args: &[&str]) {
    let out = run(env, repo, &[&["install"], args, &["--yes"]].concat());
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

/// An install that dies after its first rename.
fn unfinished(env: &Env, cwd: &Path, args: &[&str]) {
    let mut cmd = command(env, cwd, &[&["install"], args, &["--yes"]].concat());
    cmd.env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "1");
    let out = cmd.output().unwrap();
    assert_eq!(out.status.signal(), Some(6), "{out:?}");
}

fn worktree(env: &Env, repo: &Path) -> PathBuf {
    let other = repo.with_file_name("linked");
    let add = ["worktree", "add", "-q", other.to_str().unwrap()];
    git(env, repo, &add);
    other
}

/// Installs, updates to version 2 and brings the files of version 1 back, as a checkout of an older
/// commit would.
fn checked_out(env: &Env, args: &[&str], files: &[PathBuf], repo: &Path) {
    installed(env, repo, args);
    let old: Vec<Vec<u8>> = files.iter().map(|f| fs::read(f).unwrap()).collect();
    let mut update = command(
        env,
        repo,
        &[&["install", "update"], args, &["--yes"]].concat(),
    );
    let out = update.env("BLINDHUNK_TEST_ADAPTER_VERSION", "2").output();
    assert_eq!(out.unwrap().status.code(), Some(0));
    for (file, bytes) in files.iter().zip(old) {
        write(file, bytes);
    }
}

/// The file without its `hooks` block.
fn drop_hooks(file: &Path) {
    let installed = fs::read_to_string(file).unwrap();
    let hooks = installed.find("# >>> blindhunk:fixture-toml:hooks ");
    write(file, &installed[..hooks.unwrap()]);
}

/// A case of the table below: its name, and what leads there.
type Led = (&'static str, fn(&Env, &Path));

#[test]
fn where_doctor_names_update_or_repair_following_it_changes_the_state() {
    const TOML: &[&str] = &["--host", "fixture-toml"];
    const USER: &[&str] = &["--host", "fixture-toml", "--scope", "user"];
    const ALL: &[&str] = &["--host", "agents-md,fixture-toml,fixture-json"];
    let v2 = [("BLINDHUNK_TEST_ADAPTER_VERSION", "2")];
    let cases: [Led; 7] = [
        ("older blocks and file", |env, repo| {
            let files = ["AGENTS.md", SETTINGS, SEPARATE].map(|rel| repo.join(rel));
            checked_out(env, ALL, &files, repo);
        }),
        ("a block missing beside an older one", |env, repo| {
            installed(env, repo, TOML);
            drop_hooks(&repo.join(SETTINGS));
        }),
        ("older user blocks", |env, repo| {
            checked_out(env, USER, &[env.home.join(SETTINGS)], repo);
        }),
        ("an unfinished install", |env, repo| {
            unfinished(env, repo, ALL);
        }),
        ("an unfinished user install", |env, repo| {
            unfinished(env, repo, USER);
        }),
        ("an unfinished install of another worktree", |env, repo| {
            unfinished(env, &worktree(env, repo), TOML);
        }),
        (
            "an unfinished install of a removed worktree",
            |env, repo| {
                let other = worktree(env, repo);
                unfinished(env, &other, TOML);
                fs::remove_dir_all(other).unwrap();
            },
        ),
    ];
    for (case, prepare) in cases {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        prepare(&env, &repo);
        let before = report_with(&env, &repo, &v2);
        let commands = named(&before);
        assert!(!commands.is_empty(), "{case}: {before}");
        for args in commands {
            for yes in [false, true] {
                let mut all = args.clone();
                all.extend(yes.then_some("--yes"));
                let mut cmd = command(&env, &repo, &all);
                let out = cmd.envs(v2).output().unwrap();
                assert_eq!(out.status.code(), Some(0), "{case}: {out:?}");
            }
        }
        let after = report_with(&env, &repo, &v2);
        assert_ne!(before["domains"], after["domains"], "{case}");
    }
}

#[test]
fn update_and_repair_are_not_named_where_they_would_do_nothing() {
    let v2 = [("BLINDHUNK_TEST_ADAPTER_VERSION", "2")];
    let missing = "fixture-toml:.fixturehost/settings.toml:hooks";

    // An older block that no journal records: `update` adds nothing beside it.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    put(&repo, "fixture-toml");
    drop_hooks(&repo.join(SETTINGS));
    let now = report_with(&env, &repo, &v2);
    assert_eq!(named(&now), BTreeSet::new(), "{now}");
    let remedy = item(&now, "adapters", missing)["remedy"].as_str().unwrap();
    assert!(remedy.starts_with("remove the fixture-toml block"), "{now}");

    // An older file that the journal wrote once and records no more.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let host: &[&str] = &["--host", "fixture-json"];
    installed(&env, &repo, host);
    let old = fs::read(repo.join(SEPARATE)).unwrap();
    installed(&env, &repo, &[&["uninstall"], host].concat());
    write(&repo.join(SEPARATE), old);
    let now = report_with(&env, &repo, &v2);
    assert_eq!(named(&now), BTreeSet::new(), "{now}");

    // A transaction with an adapter that this build does not have: `repair` needs an upgrade.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let mut rows = put(&repo, "agents-md");
    for row in &mut rows {
        row.adapter = "later-host".to_owned();
    }
    journal(&env, SetupScope::Project(&project_id(&repo)), &rows, false);
    let now = report(&env, &repo);
    let remedies = now.to_string();
    assert!(
        remedies.contains("upgrade blindhunk, then run blindhunk install repair"),
        "{now}"
    );
}
