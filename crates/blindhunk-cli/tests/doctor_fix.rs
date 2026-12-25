#![cfg(all(unix, feature = "test-hooks"))]
//! `blindhunk doctor --fix` (REQ-005, AC-006, DEC-024, DEC-026).

mod setup_support;
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use setup_support::{Env, command, copy_fixture, doctor_mixed, git, manifest, run};

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn put(path: &Path, text: &str, mode: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    chmod(path, mode);
}

/// The manifest of `dir`, without the read marks that a read-only open may change.
fn stable(dir: &Path) -> BTreeMap<PathBuf, (String, u32)> {
    let mut all = manifest(dir);
    for (path, value) in &mut all {
        if path.to_string_lossy().ends_with("-shm") {
            value.0.clear();
        }
    }
    all
}

fn ok(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("{e}: {bytes:?}"))
}

fn fixes(env: &Env, cwd: &Path) -> Vec<Value> {
    let report = json(ok(&run(env, cwd, &["doctor", "--fix", "--json"])).as_bytes());
    assert!(report["applied"].is_null(), "{report}");
    report["fixes"].as_array().cloned().unwrap_or_default()
}

fn ids(fixes: &[Value]) -> Vec<&str> {
    fixes.iter().map(|f| f["id"].as_str().unwrap()).collect()
}

fn applied(report: &Value) -> Vec<(&str, &str)> {
    let all = report["applied"].as_array().unwrap();
    all.iter()
        .map(|a| (a["id"].as_str().unwrap(), a["result"].as_str().unwrap()))
        .collect()
}

/// An install that dies after its first rename.
fn unfinished(env: &Env, cwd: &Path, args: &[&str]) {
    let mut cmd = command(env, cwd, &[&["install"], args, &["--yes"]].concat());
    cmd.env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "1");
    let out = cmd.output().unwrap();
    assert_eq!(out.status.signal(), Some(6), "{out:?}");
}

fn project_db(env: &Env, cwd: &Path) -> PathBuf {
    let report = json(ok(&run(env, cwd, &["doctor", "--json"])).as_bytes());
    let id = report["root"]["root_id"].as_str().unwrap().to_owned();
    env.blindhunk_home
        .join("data/roots")
        .join(id)
        .join("setup.sqlite")
}

/// The state of AC-006: a `customized` home that keeps only its `pre_tool` hook, a pending
/// install and a store file of mode 0644.
fn ac006() -> (Env, PathBuf, PathBuf) {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    copy_fixture("homes/customized", &env.home);
    let settings = env.home.join(".fixturehost/settings.toml");
    let text = fs::read_to_string(&settings).unwrap();
    let (keep, rest) = text
        .split_once("[[hooks]]\r\nevent   = \"post_tool\"")
        .unwrap();
    let after = &rest[rest.find("[history]").unwrap()..];
    fs::write(&settings, format!("{keep}{after}")).unwrap();
    unfinished(&env, &repo, &["--host", "agents-md"]);
    let db = project_db(&env, &repo);
    chmod(&db, 0o644);
    (env, repo, db)
}

#[test]
fn fix_preview_lists_two_mechanical_and_one_design() {
    let (env, repo, db) = ac006();
    let before = [
        stable(&env.blindhunk_home),
        manifest(&env.home),
        manifest(&repo),
    ];

    let all = fixes(&env, &repo);
    let hook = format!(
        "hook-conflict:{}",
        env.home.join(".fixturehost/settings.toml").display()
    );
    assert_eq!(all.len(), 3, "{all:?}");
    assert_eq!(
        ids(&all)[..2],
        ["store-permissions", "install-repair-project"]
    );
    assert!(ids(&all)[2].starts_with(&hook), "{all:?}");
    for fix in &all[..2] {
        assert_eq!(fix["kind"], "mechanical");
        assert!(!fix["paths"].as_array().unwrap().is_empty(), "{fix}");
        assert!(!fix["action"].as_str().unwrap().is_empty(), "{fix}");
    }
    assert_eq!(all[0]["paths"], serde_json::json!([db.to_str().unwrap()]));
    let design = &all[2];
    assert_eq!(design["kind"], "design");
    assert_eq!(design["route"], "harness");
    assert_eq!(design["handoff"], "unavailable");

    let text = ok(&run(&env, &repo, &["doctor", "--fix"]));
    for id in ids(&all) {
        assert!(text.contains(id), "{id}: {text}");
    }
    assert!(text.contains(design["remedy"].as_str().unwrap()), "{text}");
    assert!(!text.contains("prepare-"), "{text}");
    assert!(
        text.ends_with("\nNOT APPLIED, rerun with --yes: blindhunk doctor --fix --yes\n"),
        "{text}"
    );
    let now = [
        stable(&env.blindhunk_home),
        manifest(&env.home),
        manifest(&repo),
    ];
    assert_eq!(now, before);
}

#[test]
fn fix_yes_applies_mechanical_and_keeps_design() {
    let (env, repo, db) = ac006();
    // What `demo prepare` and the runner keep in the store keeps its modes (DEC-024).
    let cache = env.blindhunk_home.join("cache/deps/python-x");
    put(&cache.join("lib.py"), "x\n", 0o644);
    chmod(&cache, 0o755);
    let entry = env.blindhunk_home.join("data/journal/run.jsonl");
    put(&entry, "{}\n", 0o666);
    let kept = |dir: &str| manifest(&env.blindhunk_home.join(dir));
    let theirs = [kept("cache/deps"), kept("data/journal")];
    let home = manifest(&env.home);
    let original =
        fs::read(setup_support::repo_root().join("fixtures/repos/doctor-mixed/AGENTS.md"));
    assert_ne!(
        fs::read(repo.join("AGENTS.md")).unwrap(),
        *original.as_ref().unwrap()
    );
    let listed = fixes(&env, &repo);
    let paths = serde_json::to_string(&listed).unwrap();
    assert!(
        !paths.contains("/deps") && !paths.contains("/journal"),
        "{paths}"
    );

    let report = json(ok(&run(&env, &repo, &["doctor", "--fix", "--yes", "--json"])).as_bytes());
    assert_eq!(
        applied(&report),
        [
            ("store-permissions", "applied"),
            ("install-repair-project", "applied")
        ]
    );
    assert_eq!(mode(&db), 0o600);
    assert_eq!(fs::read(repo.join("AGENTS.md")).unwrap(), original.unwrap());
    assert_eq!(manifest(&env.home), home, "a design fix was applied");
    assert_eq!([kept("cache/deps"), kept("data/journal")], theirs);

    let left = fixes(&env, &repo);
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(ids(&left)[0].starts_with("hook-conflict:"), "{left:?}");
    let text = ok(&run(&env, &repo, &["doctor", "--fix", "--yes"]));
    assert!(text.contains("nothing to apply"), "{text}");
    assert_eq!(manifest(&env.home), home);
    // With only a design fix left, a preview offers nothing to apply.
    let text = ok(&run(&env, &repo, &["doctor", "--fix"]));
    assert!(text.contains("nothing to apply"), "{text}");
    assert!(!text.contains("NOT APPLIED"), "{text}");

    // A data directory that holds only the run journal becomes a store around it.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let entry = env.blindhunk_home.join("data/journal/run.jsonl");
    put(&entry, "{}\n", 0o666);
    let journal = manifest(entry.parent().unwrap());
    assert_eq!(ids(&fixes(&env, &repo)), ["store-dirs"]);
    assert!(!env.blindhunk_home.join("cache").exists());
    let text = ok(&run(&env, &repo, &["doctor", "--fix", "--yes"]));
    assert!(text.contains("applied: store-dirs"), "{text}");
    for marker in [
        "data/.blindhunk-store",
        "cache/.blindhunk-store",
        "data/key",
    ] {
        assert_eq!(mode(&env.blindhunk_home.join(marker)), 0o600, "{marker}");
    }
    assert_eq!(manifest(entry.parent().unwrap()), journal);
    assert!(fixes(&env, &repo).is_empty());
    let report = json(ok(&run(&env, &repo, &["doctor", "--json"])).as_bytes());
    let store = &report["domains"].as_array().unwrap()[6]["items"][0];
    assert_eq!(store["status"], "available", "{store}");
}

#[test]
fn fix_prepare_python_previews_delegation_and_spawns_nothing() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let log = env.root.path().join("spawn.log");
    let call = |args: &[&str]| {
        let mut cmd = command(&env, &repo, args);
        cmd.env("BLINDHUNK_TEST_SPAWN_LOG", &log).output().unwrap()
    };
    for runtime in ["python", "typescript"] {
        let id = format!("prepare-{runtime}");
        let text = ok(&call(&["doctor", "--fix", &id]));
        let delegated = format!("demo prepare --runtime {runtime} --apply");
        assert!(text.contains(&delegated), "{text}");
        assert!(!log.exists(), "{:?}", fs::read_to_string(&log));
    }
    assert!(!env.blindhunk_home.exists());

    // With `--json` the text goes to stderr and stdout holds the report alone.
    let out = call(&["doctor", "--fix", "prepare-python", "--json"]);
    let report = json(ok(&out).as_bytes());
    assert_eq!(ids(report["fixes"].as_array().unwrap()), ["prepare-python"]);
    assert_eq!(report["fixes"][0]["kind"], "install");
    // The action names the program as it was called, so that it can be typed back.
    let action = report["fixes"][0]["action"].as_str().unwrap();
    let typed = format!(
        "run `{} demo prepare --runtime python --apply`",
        setup_support::BIN
    );
    assert_eq!(action, typed);
    assert!(report["applied"].is_null());
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("demo prepare --runtime python --apply"),
        "{said}"
    );
}

#[test]
fn fix_prepare_python_yes_returns_the_prepare_code() {
    const ARGS: &[&str] = &["doctor", "--fix", "prepare-python", "--yes"];
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let deps = env.blindhunk_home.join("cache/deps");
    // The lock of a runtime's directory is all that a preparation that fails may leave.
    let prepared = || {
        let files = if deps.exists() {
            manifest(&deps)
        } else {
            Default::default()
        };
        let files = files.into_keys().filter(|path| !deps.join(path).is_dir());
        files
            .filter(|path| !path.ends_with(".lock"))
            .collect::<Vec<_>>()
    };

    let out = run(&env, &repo, ARGS);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("remedy:") && said.contains("Docker"),
        "{said}"
    );
    assert_eq!(prepared(), Vec::<PathBuf>::new());
    let out = run(&env, &repo, &[ARGS, &["--json"]].concat());
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let report = json(&out.stdout);
    assert_eq!(applied(&report), [("prepare-python", "failed")]);

    // A `docker` that hangs: Ctrl-C ends the preparation, not the report.
    let pid = env.root.path().join("docker.pid");
    support::script(
        &env.bin.join("docker"),
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nexec /bin/sleep 600\n",
            pid.display()
        ),
    );
    for json_output in [false, true] {
        let _ = fs::remove_file(&pid);
        let mut args = ARGS.to_vec();
        args.extend(json_output.then_some("--json"));
        let mut cmd = command(&env, &repo, &args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let started = Instant::now();
        while fs::read_to_string(&pid).map_or(true, |s| !s.ends_with('\n')) {
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "docker was never called"
            );
            assert!(child.try_wait().unwrap().is_none(), "ended before docker");
            std::thread::sleep(Duration::from_millis(10));
        }
        // SAFETY: signals only the child that this test started and has not yet reaped.
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
        let (mut out, mut err) = (Vec::new(), String::new());
        child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(130), "{err}");
        assert!(err.contains("cancelled; nothing was prepared"), "{err}");
        if json_output {
            assert_eq!(applied(&json(&out)), [("prepare-python", "cancelled")]);
        }
        assert_eq!(prepared(), Vec::<PathBuf>::new());
    }
}

#[test]
fn fix_refuses_what_it_never_applies() {
    let (env, repo, _) = ac006();
    let design = ids(&fixes(&env, &repo))[2].to_owned();
    let before = [
        stable(&env.blindhunk_home),
        manifest(&env.home),
        manifest(&repo),
    ];
    for (args, said) in [
        (
            &[design.as_str(), "--yes"][..],
            "a design fix is never applied",
        ),
        (&["prepare-go"], "prepare-go"),
        (&["store-dirs"], "store-dirs"),
    ] {
        let out = run(
            &env,
            &repo,
            &[&["doctor", "--json", "--fix"], args].concat(),
        );
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        let error = &json(&out.stderr)["error"];
        assert_eq!(error["code"], "invalid_argument", "{error}");
        assert!(error["message"].as_str().unwrap().contains(said), "{error}");
    }
    let now = [
        stable(&env.blindhunk_home),
        manifest(&env.home),
        manifest(&repo),
    ];
    assert_eq!(now, before);

    // One ID previews and applies that fix alone.
    let text = ok(&run(
        &env,
        &repo,
        &["doctor", "--fix", "store-permissions", "--yes"],
    ));
    assert!(text.contains("applied: store-permissions"), "{text}");
    assert!(!text.contains("install-repair"), "{text}");
    assert_eq!(ids(&fixes(&env, &repo))[0], "install-repair-project");
}

#[test]
fn fix_ends_what_repair_ends_and_tells_what_it_keeps() {
    // The unfinished install is one of a linked worktree that is gone.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = repo.with_file_name("linked");
    git(
        &env,
        &repo,
        &["worktree", "add", "-q", other.to_str().unwrap()],
    );
    unfinished(&env, &other, &["--host", "agents-md"]);
    fs::remove_dir_all(&other).unwrap();
    let text = ok(&run(&env, &repo, &["doctor"]));
    assert!(
        text.ends_with("next step: blindhunk install repair\n"),
        "{text}"
    );
    assert_eq!(ids(&fixes(&env, &repo)), ["install-repair-project"]);
    let text = ok(&run(&env, &repo, &["doctor", "--fix", "--yes"]));
    assert!(text.contains("is marked aborted"), "{text}");
    assert!(fixes(&env, &repo).is_empty());

    // An edited file is kept, and the exit code is that of `install repair`.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    unfinished(&env, &repo, &["--host", "agents-md"]);
    let agents = repo.join("AGENTS.md");
    let edited = fs::read_to_string(&agents)
        .unwrap()
        .replace("<!-- <<<", "mine\n<!-- <<<");
    fs::write(&agents, &edited).unwrap();
    let out = run(&env, &repo, &["doctor", "--fix", "--yes", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(
        applied(&json(&out.stdout)),
        [("install-repair-project", "failed")]
    );
    let said = String::from_utf8(out.stderr).unwrap();
    let error = &json(said.lines().last().unwrap().as_bytes())["error"];
    assert_eq!(error["code"], "user_modified", "{said}");
    // The report of the repair stands before the error object.
    assert!(said.contains("\"user_modified\": true"), "{said}");
    assert!(
        error["remedy"]
            .as_str()
            .unwrap()
            .contains("blindhunk install repair"),
        "{said}"
    );
    assert_eq!(fs::read_to_string(&agents).unwrap(), edited);
    assert!(fixes(&env, &repo).is_empty());

    // Both scopes; the user one is applied with its own flag.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    unfinished(&env, &repo, &["--host", "fixture-toml", "--scope", "user"]);
    assert_eq!(ids(&fixes(&env, &repo)), ["install-repair-user"]);
    ok(&run(&env, &repo, &["doctor", "--fix", "--yes"]));
    assert!(fixes(&env, &repo).is_empty());
    assert!(!env.home.join(".fixturehost/settings.toml").exists());
}

#[test]
fn fix_lists_no_store_write_through_a_link() {
    for name in ["roots", "key", "user", "roots/BH-ROOT-0000000000000000"] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let outside = env.root.path().join("outside");
        if name == "key" {
            put(&outside, "kept", 0o644);
        } else {
            fs::create_dir(&outside).unwrap();
            chmod(&outside, 0o755);
        }
        let data = env.blindhunk_home.join("data");
        put(
            &data.join(".blindhunk-store"),
            "blindhunk-store v1\n",
            0o600,
        );
        chmod(&data, 0o700);
        assert_eq!(ids(&fixes(&env, &repo)), ["store-dirs"], "{name}");
        // `Store::open` would tighten what the link leads to.
        let parent = data.join(name).parent().unwrap().to_owned();
        fs::create_dir_all(&parent).unwrap();
        chmod(&parent, 0o700);
        symlink(&outside, data.join(name)).unwrap();
        let before = mode(&outside);
        assert!(fixes(&env, &repo).is_empty(), "{name}");
        ok(&run(&env, &repo, &["doctor", "--fix", "--yes"]));
        assert_eq!(mode(&outside), before, "{name}");
        assert!(!env.blindhunk_home.join("cache").exists(), "{name}");
    }
}

/// A home whose store `--fix` has made.
fn stored() -> (Env, PathBuf) {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    ok(&run(&env, &repo, &["doctor", "--fix", "--yes"]));
    (env, repo)
}

/// A run in which the mode change of one file name is refused or ignored.
fn faulted(env: &Env, cwd: &Path, args: &[&str], fault: &str) -> Output {
    let mut cmd = command(env, cwd, args);
    cmd.env("BLINDHUNK_TEST_CHMOD", fault).output().unwrap()
}

/// The error objects of `--json`, in their order.
fn errors(out: &Output) -> Vec<Value> {
    let said = String::from_utf8_lossy(&out.stderr);
    let lines = said.lines().filter(|l| l.starts_with("{\"error\""));
    lines.map(|l| json(l.as_bytes())["error"].clone()).collect()
}

fn field<'a>(of: &'a Value, key: &str) -> &'a str {
    of[key].as_str().unwrap_or_else(|| panic!("{key}: {of}"))
}

/// The message of the write that was lost.
fn lost(out: &Output) -> String {
    let found = errors(out).into_iter().find(|e| e["code"] == "io_error");
    field(&found.unwrap_or_else(|| panic!("{out:?}")), "message").to_owned()
}

const YES: &[&str] = &["doctor", "--fix", "--yes", "--json"];

#[test]
fn store_permissions_tries_every_path_and_names_each_that_stays_open() {
    let (env, repo) = stored();
    let data = env.blindhunk_home.join("data");
    let markers = [
        data.join(".blindhunk-store"),
        env.blindhunk_home.join("cache/.blindhunk-store"),
    ];
    let key = data.join("key");
    let loosen = || {
        for file in markers.iter().chain([&key]) {
            chmod(file, 0o644);
        }
    };
    loosen();
    let out = faulted(&env, &repo, YES, "refused:.blindhunk-store");
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(
        applied(&json(&out.stdout)),
        [("store-permissions", "failed")]
    );
    assert_eq!(mode(&key), 0o600);
    let said = errors(&out);
    assert_eq!(said.len(), 2, "{out:?}");
    for marker in &markers {
        let named = marker.to_str().unwrap();
        let error = said.iter().find(|e| field(e, "message").contains(named));
        let remedy = field(
            error.unwrap_or_else(|| panic!("{named}: {out:?}")),
            "remedy",
        );
        assert!(remedy.contains("chown"), "{remedy}");
        assert!(!remedy.contains("aside"), "{remedy}");
        assert_eq!(mode(marker), 0o644);
    }

    // A file system that accepts the change and ignores it.
    loosen();
    let out = faulted(&env, &repo, YES, "ignored:key");
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let said = errors(&out);
    assert_eq!(said.len(), 1, "{out:?}");
    let message = field(&said[0], "message");
    assert!(message.contains(key.to_str().unwrap()), "{message}");
    assert!(message.contains("did not keep"), "{message}");
}

#[test]
fn every_fix_that_fails_is_told_and_the_first_one_gives_the_code() {
    // Two fixes fail: a store file stays open, and the repair keeps an edited file.
    let broken = || {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        unfinished(&env, &repo, &["--host", "agents-md"]);
        let agents = repo.join("AGENTS.md");
        let edited = fs::read_to_string(&agents)
            .unwrap()
            .replace("<!-- <<<", "mine\n<!-- <<<");
        fs::write(&agents, edited).unwrap();
        chmod(&project_db(&env, &repo), 0o644);
        (env, repo)
    };
    let fault = "refused:setup.sqlite";
    let (env, repo) = broken();
    let out = faulted(&env, &repo, &["doctor", "--fix", "--yes"], fault);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(said.matches("remedy: ").count(), 2, "{said}");

    let (env, repo) = broken();
    let out = faulted(&env, &repo, YES, fault);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let said = errors(&out);
    let codes: Vec<&str> = said.iter().map(|e| field(e, "code")).collect();
    assert_eq!(codes, ["user_modified", "store_error"], "{out:?}");
    // The error object of the run is the last line.
    let last = String::from_utf8_lossy(&out.stderr);
    let last = json(last.lines().last().unwrap().as_bytes());
    assert_eq!(last["error"]["code"], "store_error", "{out:?}");

    // A write that is lost after a fix names it as applied.
    let (env, repo) = stored();
    chmod(&env.blindhunk_home.join("data/key"), 0o644);
    let mut cmd = command(&env, &repo, YES);
    cmd.stdout(fs::File::create("/dev/full").unwrap());
    let out = cmd.output().unwrap();
    let message = lost(&out);
    assert!(message.contains("applied: store-permissions)"), "{out:?}");

    let (env, repo) = broken();
    let mut cmd = command(&env, &repo, YES);
    cmd.stdout(fs::File::create("/dev/full").unwrap());
    let out = cmd.output().unwrap();
    let message = lost(&out);
    let both = "applied: store-permissions; failed: install-repair-project";
    assert!(message.contains(both), "{out:?}");

    // What cannot be written does not hide the fix that failed.
    let (env, repo) = broken();
    let mut cmd = command(&env, &repo, YES);
    cmd.env("BLINDHUNK_TEST_CHMOD", fault);
    cmd.stdout(fs::File::create("/dev/full").unwrap());
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let said = errors(&out);
    let written = said.iter().find(|e| field(e, "code") == "io_error");
    let written = field(written.unwrap_or_else(|| panic!("{out:?}")), "message");
    let codes: Vec<&str> = said.iter().map(|e| field(e, "code")).collect();
    for code in ["user_modified", "store_error"] {
        assert!(codes.contains(&code), "{out:?}");
    }
    assert!(
        written.contains("failed: store-permissions, install-repair-project"),
        "{written}"
    );
}

#[test]
fn what_cannot_be_listed_is_told_and_is_not_success() {
    let (env, repo) = stored();
    let data = env.blindhunk_home.join("data");
    chmod(&data.join("key"), 0o644);
    let closed = data.join("roots/BH-ROOT-0000000000000000");
    fs::create_dir(&closed).unwrap();
    chmod(&closed, 0o000);
    let preview = ok(&run(&env, &repo, &["doctor", "--fix"]));
    let out = run(&env, &repo, &["doctor", "--fix", "--yes"]);
    chmod(&closed, 0o700);
    assert!(preview.contains("cannot list"), "{preview}");
    assert!(preview.contains(closed.to_str().unwrap()), "{preview}");
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains(closed.to_str().unwrap()), "{said}");
}

#[test]
fn what_a_fix_makes_visible_is_named_and_not_applied() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    unfinished(&env, &repo, &["--host", "agents-md"]);
    let db = project_db(&env, &repo);
    let agents = fs::read(repo.join("AGENTS.md")).unwrap();
    chmod(&db, 0o000);
    let preview = ok(&run(&env, &repo, &["doctor", "--fix"]));
    assert!(preview.contains("cannot list"), "{preview}");

    let text = ok(&run(&env, &repo, &["doctor", "--fix", "--yes"]));
    assert!(text.contains("applied: store-permissions"), "{text}");
    let again = "blindhunk doctor --fix install-repair-project --yes";
    assert!(text.contains(again), "{text}");
    assert_eq!(mode(&db), 0o600);
    assert_eq!(fs::read(repo.join("AGENTS.md")).unwrap(), agents);

    chmod(&db, 0o000);
    let report = json(ok(&run(&env, &repo, YES)).as_bytes());
    assert_eq!(applied(&report), [("store-permissions", "applied")]);
    let shown = report["fixes"].as_array().unwrap();
    let new = shown.iter().rfind(|f| f["id"] == "install-repair-project");
    let remedy = field(new.unwrap_or_else(|| panic!("{report}")), "remedy");
    assert!(remedy.contains(again), "{remedy}");
}

/// The files below `dirs` and their contents, without what is git's own.
fn files(dirs: &[&Path]) -> BTreeMap<PathBuf, String> {
    let mut all = BTreeMap::new();
    for dir in dirs {
        for (path, (content, _)) in manifest(dir) {
            let at = dir.join(&path);
            if !path.starts_with(".git") && !at.is_dir() {
                all.insert(at, content);
            }
        }
    }
    all
}

/// The paths that the preview lists for `id` are the files that `--yes` changes below `dirs`.
fn preview_names_the_changes(env: &Env, repo: &Path, id: &str, dirs: &[&Path]) {
    let listed = fixes(env, repo);
    let paths = listed.iter().find(|f| f["id"] == id);
    let paths = paths.unwrap_or_else(|| panic!("{listed:?}"))["paths"].clone();
    let mut paths: Vec<PathBuf> = serde_json::from_value(paths).unwrap();
    paths.sort();
    let before = files(dirs);
    ok(&run(env, repo, &["doctor", "--fix", "--yes"]));
    let after = files(dirs);
    let mut changed: Vec<PathBuf> = before.keys().chain(after.keys()).cloned().collect();
    changed.sort();
    changed.dedup();
    // The temporary name that the interrupted publish left is not a file of the user.
    let left = |path: &PathBuf| {
        let temp = path.to_string_lossy().contains(".bh-tmp-");
        temp && before.contains_key(path) && !after.contains_key(path)
    };
    changed.retain(|path| !left(path) && before.get(path) != after.get(path));
    assert_eq!(changed.len(), 2, "{changed:?}");
    assert_eq!(paths, changed);
}

#[test]
fn the_preview_names_every_file_that_the_repair_changes() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = repo.with_file_name("linked");
    git(
        &env,
        &repo,
        &["worktree", "add", "-q", other.to_str().unwrap()],
    );
    ok(&run(
        &env,
        &repo,
        &["install", "--host", "agents-md", "--yes"],
    ));
    fs::remove_file(repo.join("AGENTS.md")).unwrap();
    unfinished(&env, &other, &["--host", "agents-md"]);
    preview_names_the_changes(&env, &repo, "install-repair-project", &[&repo, &other]);

    let env = Env::new();
    let repo = doctor_mixed(&env);
    let toml = ["--host", "fixture-toml", "--scope", "user"];
    let before = files(&[&env.home]);
    ok(&run(
        &env,
        &repo,
        &[&["install"], &toml[..], &["--yes"]].concat(),
    ));
    for (path, _) in files(&[&env.home]) {
        if !before.contains_key(&path) {
            fs::remove_file(path).unwrap();
        }
    }
    unfinished(&env, &repo, &["--host", "fixture-json", "--scope", "user"]);
    preview_names_the_changes(&env, &repo, "install-repair-user", &[&env.home]);
}

#[test]
fn the_preview_names_what_the_repair_keeps() {
    for link in [false, true] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        unfinished(&env, &repo, &["--host", "agents-md"]);
        let agents = repo.join("AGENTS.md");
        if link {
            let outside = env.root.path().join("outside");
            fs::rename(&agents, &outside).unwrap();
            symlink(&outside, &agents).unwrap();
        } else {
            let text = fs::read_to_string(&agents).unwrap();
            fs::write(&agents, text.replace("<!-- <<<", "mine\n<!-- <<<")).unwrap();
        }
        let listed = fixes(&env, &repo);
        let fix = listed.iter().find(|f| f["id"] == "install-repair-project");
        let fix = fix.unwrap_or_else(|| panic!("{listed:?}"));
        let agents = agents.to_str().unwrap();
        assert!(!fix["paths"].to_string().contains(agents), "{fix}");
        let action = field(fix, "action");
        let cause = if link {
            format!("`{agents}` is a link or not a regular file")
        } else {
            format!("cannot restore `{agents}`: ")
        };
        assert!(action.contains(&cause), "link {link}: {action}");
        // Only a file that cannot be changed keeps the transaction open.
        let open = action
            .contains("no other deleted block is created again while a file cannot be changed");
        assert_eq!(open, link, "{action}");
    }
}

/// The `install-repair-project` fix of a preview.
fn repair_fix(env: &Env, cwd: &Path) -> Value {
    let listed = fixes(env, cwd);
    let fix = listed.iter().find(|f| f["id"] == "install-repair-project");
    fix.unwrap_or_else(|| panic!("{listed:?}")).clone()
}

fn linked(env: &Env, repo: &Path) -> PathBuf {
    let other = repo.with_file_name("linked");
    let at = other.to_str().unwrap();
    git(env, repo, &["worktree", "add", "-q", at]);
    other
}

#[test]
fn a_file_that_is_stuck_beside_the_pending_ones_does_not_stop_the_creation() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = linked(&env, &repo);
    let host = ["--host", "agents-md", "--yes"];
    for cwd in [&repo, &other] {
        ok(&run(&env, cwd, &[&["install"], &host[..]].concat()));
    }
    let mut cmd = command(
        &env,
        &other,
        &["install", "uninstall", "--host", "agents-md", "--yes"],
    );
    cmd.env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "1");
    assert_eq!(cmd.output().unwrap().status.signal(), Some(6));
    chmod(&repo.join("AGENTS.md"), 0o444);

    let fix = repair_fix(&env, &repo);
    let action = field(&fix, "action");
    assert!(!action.contains("deleted block is created"), "{action}");
    // The stuck file beside the pending ones is named, and no file that is there is called gone.
    let stuck = repo.join("AGENTS.md");
    assert!(action.contains(stuck.to_str().unwrap()), "{action}");
    assert!(!action.contains("only marked aborted"), "{action}");
    let back = other.join("AGENTS.md");
    let paths = fix["paths"].to_string();
    assert!(paths.contains(back.to_str().unwrap()), "{fix}");
    let out = run(&env, &repo, &["doctor", "--fix", "--yes"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(back.exists(), "{out:?}");
}

#[test]
fn a_pending_file_is_put_back_by_creating_it_while_another_is_stuck() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let hosts = ["--host", "agents-md,fixture-toml,fixture-json", "--yes"];
    ok(&run(&env, &repo, &[&["install"], &hosts[..]].concat()));
    let uninstall = [&["install", "uninstall"], &hosts[..]].concat();
    let mut cmd = command(&env, &repo, &uninstall);
    cmd.env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "2");
    assert_eq!(cmd.output().unwrap().status.signal(), Some(6));
    let agents = repo.join("AGENTS.md");
    let _ = fs::remove_file(&agents);
    fs::create_dir(&agents).unwrap();

    let fix = repair_fix(&env, &repo);
    let action = field(&fix, "action");
    let note = "no other deleted block is created again while a file cannot be changed";
    assert!(action.contains(note), "{action}");
    let paths: Vec<PathBuf> = serde_json::from_value(fix["paths"].clone()).unwrap();
    assert!(paths.iter().any(|path| !path.exists()), "{fix}");
    let out = run(&env, &repo, &["doctor", "--fix", "--yes"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(paths.iter().all(|path| path.exists()), "{out:?}");
}

#[test]
fn a_pending_file_that_is_gone_is_named_with_what_happens() {
    // The worktree of the pending install is gone.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = linked(&env, &repo);
    unfinished(&env, &other, &["--host", "agents-md"]);
    let gone = other.join("AGENTS.md");
    fs::remove_dir_all(&other).unwrap();
    let fix = repair_fix(&env, &repo);
    let action = field(&fix, "action");
    assert!(action.contains(gone.to_str().unwrap()), "{action}");
    assert!(action.contains("only marked aborted"), "{action}");

    // A file that was there before the pending install was deleted afterwards.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let agents = repo.join("AGENTS.md");
    fs::write(&agents, "mine\n").unwrap();
    unfinished(&env, &repo, &["--host", "agents-md"]);
    fs::remove_file(&agents).unwrap();
    let fix = repair_fix(&env, &repo);
    let action = field(&fix, "action");
    assert!(action.contains(agents.to_str().unwrap()), "{action}");
    assert!(action.contains("it was removed"), "{action}");
}

#[test]
fn a_closed_directory_does_not_hide_the_other_loose_files() {
    let gone = "data/roots/BH-ROOT-0000000000000000";
    for (rel, closed_mode) in [(gone, 0o000), (gone, 0o600), ("cache", 0o000)] {
        let (env, repo) = stored();
        let key = env.blindhunk_home.join("data/key");
        chmod(&key, 0o666);
        let closed = env.blindhunk_home.join(rel);
        fs::create_dir_all(&closed).unwrap();
        fs::write(closed.join("history.sqlite"), "").unwrap();
        // A directory whose marker is a link is not the store's.
        let cache = env.blindhunk_home.join("cache");
        let marker = env.root.path().join("marker");
        fs::rename(cache.join(".blindhunk-store"), &marker).unwrap();
        symlink(&marker, cache.join(".blindhunk-store")).unwrap();
        chmod(&cache, 0o755);
        chmod(&closed, closed_mode);
        // What a link leads to is not listed.
        let outside = env.root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        put(&outside.join("install.lock"), "", 0o666);
        let user = env.blindhunk_home.join("data/user");
        let _ = fs::remove_dir_all(&user);
        symlink(&outside, &user).unwrap();
        let preview = ok(&run(&env, &repo, &["doctor", "--fix"]));
        let listed = fixes(&env, &repo);
        let out = run(&env, &repo, YES);
        chmod(&closed, 0o700);
        let named = closed.to_str().unwrap();
        assert!(preview.contains("cannot list"), "{rel}: {preview}");
        assert!(preview.contains(named), "{rel}: {preview}");
        let fix = listed.iter().find(|f| f["id"] == "store-permissions");
        let paths = fix.unwrap_or_else(|| panic!("{listed:?}"))["paths"].to_string();
        assert!(paths.contains(key.to_str().unwrap()), "{rel}: {paths}");
        assert!(!paths.contains("install.lock"), "{rel}: {paths}");
        assert!(!paths.contains("/cache"), "{rel}: {paths}");
        // A directory that cannot be read is told and not changed.
        assert!(!paths.contains(&format!("\"{named}\"")), "{rel}: {paths}");
        assert_eq!(out.status.code(), Some(3), "{rel}: {out:?}");
        assert_eq!(mode(&key), 0o600, "{rel}");
        let said = errors(&out);
        assert_eq!(said.len(), 1, "{rel}: {out:?}");
        assert!(field(&said[0], "message").contains(named), "{rel}: {out:?}");
        assert!(
            field(&said[0], "remedy").contains("chown"),
            "{rel}: {out:?}"
        );
        let remedy = field(fix.unwrap(), "remedy");
        assert!(
            remedy.contains(&format!("make `{named}` yours (`chown`)")),
            "{remedy}"
        );
        let report = json(&out.stdout);
        let done = applied(&report);
        assert!(
            done.contains(&("store-permissions", "failed")),
            "{rel}: {done:?}"
        );
    }

    // Nothing foreign is listed or changed while one root is closed; the sidecars and backups
    // of a database are the store's.
    let (env, repo) = stored();
    let data = env.blindhunk_home.join("data");
    let cache = env.blindhunk_home.join("cache");
    let root = data.join("roots/BH-ROOT-1111111111111111");
    for dir in [&root, &data.join("user"), &data.join("roots/notes")] {
        fs::create_dir_all(dir).unwrap();
        chmod(dir, 0o700);
    }
    let foreign = [
        data.join("roots/notes"),
        root.join("theirs.txt"),
        data.join("user/theirs.txt"),
        cache.clone(),
    ];
    put(&foreign[1], "", 0o644);
    put(&foreign[2], "", 0o644);
    put(&cache.join(".blindhunk-store"), "other\n", 0o600);
    chmod(&foreign[0], 0o755);
    chmod(&cache, 0o755);
    let own = [
        root.join("setup.sqlite-wal"),
        root.join("history.sqlite.bak"),
    ];
    for file in &own {
        put(file, "", 0o644);
    }
    let closed = data.join("roots/BH-ROOT-0000000000000000");
    let second = data.join("roots/BH-ROOT-2222222222222222");
    for dir in [&closed, &second] {
        fs::create_dir(dir).unwrap();
        chmod(dir, 0o000);
    }
    let before = foreign.each_ref().map(|path| mode(path));
    let listed = fixes(&env, &repo);
    let out = run(&env, &repo, YES);
    chmod(&closed, 0o700);
    chmod(&second, 0o700);
    let fix = listed.iter().find(|f| f["id"] == "store-permissions");
    let fix = fix.unwrap_or_else(|| panic!("{listed:?}"));
    for dir in [&closed, &second] {
        let named = format!("`{}`", dir.display());
        assert!(field(fix, "remedy").contains(&named), "{fix}");
    }
    let paths = fix["paths"].clone();
    let paths: Vec<PathBuf> = serde_json::from_value(paths).unwrap();
    for path in &foreign {
        assert!(!paths.contains(path), "{paths:?}");
    }
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(foreign.each_ref().map(|path| mode(path)), before, "{out:?}");
    for file in &own {
        assert!(paths.contains(file), "{paths:?}");
        assert_eq!(mode(file), 0o600, "{out:?}");
    }
}

#[test]
fn a_store_that_cannot_be_read_or_located_is_not_nothing_to_apply() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let fresh = ok(&run(&env, &repo, &["doctor", "--fix"]));
    assert!(fresh.contains("store-dirs"), "{fresh}");
    assert!(!fresh.contains("ends the reuse"), "{fresh}");

    let (env, repo) = stored();
    let data = env.blindhunk_home.join("data");
    for (home, named) in [
        (env.blindhunk_home.clone(), data.to_str().unwrap()),
        (PathBuf::from("rel"), "BLINDHUNK_HOME"),
    ] {
        let at = |args: &[&str]| {
            let mut cmd = command(&env, &repo, args);
            cmd.env("BLINDHUNK_HOME", &home).output().unwrap()
        };
        chmod(&data, 0o000);
        let preview = ok(&at(&["doctor", "--fix"]));
        let report = json(ok(&at(&["doctor", "--fix", "--json"])).as_bytes());
        let out = at(&["doctor", "--fix", "--yes"]);
        chmod(&data, 0o700);
        assert!(preview.contains("cannot list"), "{preview}");
        assert!(preview.contains(named), "{preview}");
        assert!(!preview.contains("nothing to apply"), "{preview}");
        assert!(!preview.contains("rerun with --yes"), "{preview}");
        let fixes = report["fixes"].as_array().unwrap();
        let fix = fixes.iter().find(|f| f["id"] == "store-permissions");
        let remedy = field(fix.unwrap_or_else(|| panic!("{report}")), "remedy");
        assert_eq!(
            remedy.contains("chown"),
            named != "BLINDHUNK_HOME",
            "{remedy}"
        );
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains(named), "{said}");
    }
}

/// What a killed writer leaves: the database and its `-wal` without the `-shm`.
fn wal_without_shm(db: &Path) {
    let writer = rusqlite::Connection::open(db).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE z (x); INSERT INTO z VALUES (1)")
        .unwrap();
    let wal = db.with_file_name("setup.sqlite-wal");
    let kept = [db, &wal].map(|path| fs::read(path).unwrap());
    drop(writer);
    for (path, bytes) in [db, &wal].into_iter().zip(kept) {
        put_bytes(path, &bytes);
    }
    let _ = fs::remove_file(db.with_file_name("setup.sqlite-shm"));
}

/// What a writer killed while it restarted the `-wal` leaves: a new header that the `-shm` does not
/// know.
fn unfinished_write(db: &Path) {
    let writer = rusqlite::Connection::open(db).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE z (x); INSERT INTO z VALUES (1)")
        .unwrap();
    let [wal, shm] = ["-wal", "-shm"].map(|end| beside(db, end));
    let mut kept = [db, &wal, &shm].map(|path| fs::read(path).unwrap());
    drop(writer);
    kept[1].truncate(32);
    kept[1][16] ^= 1;
    for (path, bytes) in [db, &wal, &shm].into_iter().zip(kept) {
        put_bytes(path, &bytes);
    }
}

fn put_bytes(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    chmod(path, 0o600);
}

/// The `store` item of `doctor`.
fn store_item(env: &Env, cwd: &Path) -> Value {
    let report = json(ok(&run(env, cwd, &["doctor", "--json"])).as_bytes());
    let domains = report["domains"].as_array().unwrap().iter();
    let mut items = domains.flat_map(|d| d["items"].as_array().unwrap());
    let item = items.find(|i| i["id"] == "store");
    item.unwrap_or_else(|| panic!("{report}")).clone()
}

/// Moves `path` out of the store and leaves a link to it.
fn link_away(env: &Env, path: &Path) -> PathBuf {
    let moved = env.root.path().join("moved");
    fs::rename(path, &moved).unwrap();
    symlink(&moved, path).unwrap();
    moved
}

#[test]
fn the_remedy_of_a_journal_that_cannot_be_read_fits_its_cause() {
    for (state, says) in [
        ("wal", "only if that fails, "),
        ("unfinished", "only if that fails, "),
        ("damaged", "only if that fails, "),
        ("newer", "upgrade blindhunk"),
        ("busy", "close other blindhunk processes, then rerun"),
        ("denied", "blindhunk doctor --fix --yes"),
        ("wal denied", "blindhunk doctor --fix --yes"),
        ("closed", " readable, then rerun blindhunk doctor"),
        ("link", " in place of the link "),
        ("wal linked", "replace the link "),
        ("shm linked", "replace the link "),
        ("dir", " aside, then rerun blindhunk doctor"),
        ("unsearchable", " searchable (`chmod u+x`)"),
    ] {
        for scope in ["project", "user"] {
            // One wait for the lock is enough: the scope changes nothing about it.
            if state == "busy" && scope == "user" {
                continue;
            }
            let (env, repo) = stored();
            let (host, db) = if scope == "user" {
                let db = env.blindhunk_home.join("data/user/setup.sqlite");
                ("fixture-toml", db)
            } else {
                ("agents-md", project_db(&env, &repo))
            };
            let install = ["install", "--host", host, "--scope", scope, "--yes"];
            ok(&run(&env, &repo, &install));
            let approvals = |db: &Path| -> i64 {
                let conn = rusqlite::Connection::open(db).unwrap();
                let count = "SELECT count(*) FROM approvals";
                conn.query_row(count, [], |row| row.get(0)).unwrap()
            };
            let approved = (state == "wal" || state == "unfinished").then(|| approvals(&db));
            let dir = db.parent().unwrap().to_owned();
            let wal = db.with_file_name("setup.sqlite-wal");
            let mut holder = None;
            match state {
                "wal" => wal_without_shm(&db),
                "unfinished" => unfinished_write(&db),
                "newer" => {
                    let conn = rusqlite::Connection::open(&db).unwrap();
                    conn.pragma_update(None, "user_version", 99).unwrap();
                }
                "busy" => {
                    let conn = rusqlite::Connection::open(&db).unwrap();
                    conn.execute_batch(
                        "PRAGMA journal_mode=WAL; CREATE TABLE z (x); \
                         PRAGMA locking_mode=EXCLUSIVE; INSERT INTO z VALUES (1)",
                    )
                    .unwrap();
                    holder = Some(conn);
                }
                "damaged" => put_bytes(&db, &[b'x'; 4096]),
                "denied" => chmod(&db, 0o000),
                "wal denied" => {
                    wal_without_shm(&db);
                    chmod(&wal, 0o000);
                }
                "closed" => chmod(&dir, 0o000),
                "link" => drop(link_away(&env, &db)),
                "wal linked" => {
                    wal_without_shm(&db);
                    link_away(&env, &wal);
                }
                "shm linked" => {
                    wal_without_shm(&db);
                    let shm = db.with_file_name("setup.sqlite-shm");
                    put_bytes(&shm, &[0; 32768]);
                    link_away(&env, &shm);
                }
                "dir" => {
                    fs::remove_file(&db).unwrap();
                    fs::create_dir(&db).unwrap();
                    chmod(&db, 0o700);
                }
                _ => chmod(&dir, 0o600),
            }
            let listed = fixes(&env, &repo);
            let item = store_item(&env, &repo);
            drop(holder);
            chmod(&dir, 0o700);
            let id = format!("install-repair-{scope}");
            let fix = listed.iter().find(|f| f["id"] == id.as_str());
            let fix = fix.unwrap_or_else(|| panic!("{state}: {listed:?}"));
            let remedy = field(fix, "remedy");
            assert_eq!(remedy, field(&item, "remedy"), "{state} {scope}");
            assert!(remedy.contains(says), "{state} {scope}: {remedy}");
            assert!(!remedy.contains("chown"), "{remedy}");
            if state == "wal" || state == "unfinished" || state == "damaged" {
                let flag = if scope == "user" { " --scope user" } else { "" };
                let repair = format!("`blindhunk install repair{flag} --yes`");
                assert!(remedy.contains(&repair), "{state} {scope}: {remedy}");
            }
            if let Some(approved) = approved {
                // The preview fails, names the repair, and works after it; a configuration that
                // waits for approval is not approved.
                let config = "schema_version = 1\n[repair]\nmax_iterations = 1\n";
                fs::write(repo.join(".blindhunk.toml"), config).unwrap();
                let reason = if state == "wal" {
                    "(wal_without_shm)"
                } else {
                    "(unfinished_write)"
                };
                let flag = if scope == "user" { " --scope user" } else { "" };
                let repair = format!("run `blindhunk install repair{flag} --yes`");
                let preview = ["install", "--host", host, "--scope", scope];
                let out = run(&env, &repo, &preview);
                assert_eq!(out.status.code(), Some(3), "{state} {scope}: {out:?}");
                let said = String::from_utf8_lossy(&out.stderr);
                assert!(said.contains(reason), "{state} {scope}: {said}");
                assert!(said.contains(&repair), "{state} {scope}: {said}");
                let line = said.lines().find_map(|line| line.strip_prefix("remedy: "));
                let line = line.unwrap_or_else(|| panic!("{said}"));
                assert!(line.contains(&repair[4..]), "{state} {scope}: {line}");
                ok(&run(
                    &env,
                    &repo,
                    &["install", "repair", "--scope", scope, "--yes"],
                ));
                ok(&run(&env, &repo, &preview));
                assert_eq!(approvals(&db), approved, "{state} {scope}");
                // Approvals are in the journal of the project, which the user's repair leaves alone.
                let project = project_db(&env, &repo);
                assert!(
                    project == db || !project.exists(),
                    "{state}: {}",
                    project.display()
                );
                let after = ok(&run(&env, &repo, &["doctor", "--fix"]));
                assert!(!after.contains("cannot list"), "{after}");
                assert!(!after.contains(&id), "{after}");
            }
        }
    }
}

fn beside(db: &Path, end: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(end);
    name.into()
}

#[test]
fn following_the_remedy_of_a_linked_journal_keeps_the_unfinished_install() {
    // The last case has an empty `-wal` beside the target, which counts as none.
    for (scope, target_has_wal, empty) in [
        ("project", false, false),
        ("user", false, false),
        ("project", true, false),
        ("project", false, true),
    ] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let host = if scope == "user" {
            "fixture-toml"
        } else {
            "agents-md"
        };
        unfinished(&env, &repo, &["--host", host, "--scope", scope]);
        let (db, installed) = if scope == "user" {
            let db = env.blindhunk_home.join("data/user/setup.sqlite");
            (db, env.home.join(".fixturehost/settings.toml"))
        } else {
            (project_db(&env, &repo), repo.join("AGENTS.md"))
        };
        assert!(beside(&db, "-wal").exists());
        let other = env.root.path().canonicalize().unwrap().join("other");
        fs::create_dir(&other).unwrap();
        let target = other.join("j.sqlite");
        fs::rename(&db, &target).unwrap();
        symlink(&target, &db).unwrap();
        if target_has_wal {
            for end in ["-wal", "-shm"] {
                fs::rename(beside(&db, end), beside(&target, end)).unwrap();
            }
            put_bytes(&beside(&db, "-wal"), b"not the log of this database");
        }
        if empty {
            put_bytes(&beside(&target, "-wal"), b"");
        }
        let id = format!("install-repair-{scope}");
        let fix = |listed: Vec<Value>| {
            let fix = listed.iter().find(|f| f["id"] == id.as_str());
            fix.unwrap_or_else(|| panic!("{scope}: {listed:?}")).clone()
        };
        let held = db.parent().unwrap().display();
        let (dir, from, at) = (other.display(), target.display(), db.display());
        let moves = if target_has_wal {
            format!(
                "move {at}-wal and {at}-shm, where they are, aside, then move {from} in place of the link {at}, and {from}-wal and {from}-shm, where they are, to {at}-wal and {at}-shm"
            )
        } else {
            let repair = if scope == "user" {
                "blindhunk install repair --scope user --yes"
            } else {
                "blindhunk install repair --yes"
            };
            format!(
                "move {from} in place of the link {at} and leave {at}-wal and {at}-shm where they are; only if the database cannot be read with them, run `{repair}`, and only if that fails too, go back to the copies and move those two aside first"
            )
        };
        let remedy = format!(
            "close other blindhunk processes and copy {dir} and {held} elsewhere, then {moves}, then rerun blindhunk doctor"
        );
        assert_eq!(field(&fix(fixes(&env, &repo)), "remedy"), remedy);
        // The static remedy of the error sends to the item that names the paths.
        let out = run(&env, &repo, YES);
        let said = errors(&out);
        let error = said.last().unwrap_or_else(|| panic!("{out:?}"));
        let static_remedy = field(error, "remedy");
        for part in [
            "the `store` item of `blindhunk doctor`",
            "rerun `blindhunk doctor --fix`",
        ] {
            assert!(static_remedy.contains(part), "{static_remedy}");
        }
        // Every step that the text prints, in its order.
        let copies = env.root.path().join("copies");
        for (n, from) in [&other, db.parent().unwrap()].into_iter().enumerate() {
            let copy = copies.join(n.to_string());
            fs::create_dir_all(&copy).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_file() {
                    fs::copy(entry.path(), copy.join(entry.file_name())).unwrap();
                }
            }
        }
        if target_has_wal {
            for end in ["-wal", "-shm"] {
                let there = beside(&db, end);
                if there.exists() {
                    fs::rename(there, copies.join(format!("aside{end}"))).unwrap();
                }
            }
        }
        fs::rename(&target, &db).unwrap();
        if target_has_wal {
            for end in ["-wal", "-shm"] {
                fs::rename(beside(&target, end), beside(&db, end)).unwrap();
            }
        }
        let fix = fix(fixes(&env, &repo));
        let paths = fix["paths"].to_string();
        assert!(
            paths.contains(installed.to_str().unwrap()),
            "{scope}: {fix}"
        );
    }
}

#[test]
fn a_marker_that_cannot_be_read_is_the_path_that_is_named() {
    let (env, repo) = stored();
    let marker = env.blindhunk_home.join("data/.blindhunk-store");
    chmod(&marker, 0o000);
    let listed = fixes(&env, &repo);
    let fix = listed.iter().find(|f| f["id"] == "store-permissions");
    let fix = fix.unwrap_or_else(|| panic!("{listed:?}"));
    let named = format!("`{}`", marker.display());
    assert!(field(fix, "action").contains(&named), "{fix}");
    let remedy = field(fix, "remedy");
    assert!(
        remedy.starts_with(&format!("make {named} yours")),
        "{remedy}"
    );
    // Following it leads out.
    chmod(&marker, 0o700);
    ok(&run(&env, &repo, &["doctor", "--fix", "--yes"]));
    assert!(fixes(&env, &repo).is_empty());
    assert_eq!(mode(&marker), 0o600);
}

#[test]
fn a_closed_blindhunk_home_is_the_directory_that_is_named() {
    let (env, repo) = stored();
    chmod(&env.blindhunk_home, 0o000);
    let listed = fixes(&env, &repo);
    let item = store_item(&env, &repo);
    let out = run(&env, &repo, YES);
    chmod(&env.blindhunk_home, 0o700);
    let said = errors(&out);
    assert!(!said.is_empty(), "{out:?}");
    for error in &said {
        let remedy = field(error, "remedy");
        assert!(remedy.contains("the `store` item"), "{out:?}");
    }
    let shut = format!("make {} readable", env.blindhunk_home.display());
    let remedy = field(&item, "remedy");
    assert!(remedy.contains(&shut), "{remedy}");
    assert!(!listed.is_empty());
    for fix in &listed {
        assert_eq!(field(fix, "remedy"), remedy, "{fix}");
    }
}

#[test]
fn the_next_step_of_an_unfinished_install_runs_in_a_shell() {
    for scope in [
        &["--host", "agents-md"][..],
        &["--host", "fixture-toml", "--scope", "user"],
    ] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        unfinished(&env, &repo, scope);
        let text = ok(&run(&env, &repo, &["doctor"]));
        let next = text.lines().last().unwrap().strip_prefix("next step: ");
        let next = next.unwrap_or_else(|| panic!("{text}"));
        symlink(setup_support::BIN, env.bin.join("blindhunk")).unwrap();
        let mut shell = std::process::Command::new("/bin/sh");
        shell.args(["-c", next]).current_dir(&repo);
        let out = shell.env_clear().envs(env.vars()).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{next}: {out:?}");
    }
}

#[test]
fn the_rerun_line_keeps_the_id_and_the_policy() {
    let (env, repo) = stored();
    chmod(&env.blindhunk_home.join("data/key"), 0o644);
    let policy = env.root.path().join("policy.toml");
    put(&policy, "schema_version = 1\n", 0o600);
    let policy = format!("--policy={}", policy.display());
    for (args, rerun) in [
        (&["store-permissions"][..], "store-permissions"),
        (&[policy.as_str()], policy.as_str()),
    ] {
        let text = ok(&run(&env, &repo, &[&["doctor", "--fix"], args].concat()));
        let last =
            format!("\nNOT APPLIED, rerun with --yes: blindhunk doctor --fix {rerun} --yes\n");
        assert!(text.ends_with(&last), "{text}");
    }
}

#[test]
fn fix_judges_the_store_before_it_lists_it() {
    // A directory of the store that holds what is not the store's.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    put(&env.blindhunk_home.join("data/foreign"), "x", 0o600);
    let before = manifest(&env.blindhunk_home);
    assert!(fixes(&env, &repo).is_empty());
    ok(&run(&env, &repo, &["doctor", "--fix", "--yes"]));
    assert_eq!(manifest(&env.blindhunk_home), before);

    // The store as `--fix` leaves it is told as it is then.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let report = json(ok(&run(&env, &repo, YES)).as_bytes());
    let store = &report["domains"].as_array().unwrap()[6]["items"][0];
    assert_eq!(store["status"], "available", "{store}");

    let dirs = ["data", "cache"].map(|d| env.blindhunk_home.join(d));
    dirs.iter().for_each(|dir| chmod(dir, 0o755));
    assert_eq!(ids(&fixes(&env, &repo)), ["store-permissions"]);
    ok(&run(&env, &repo, &["doctor", "--fix", "--yes"]));
    assert_eq!(dirs.each_ref().map(|d| mode(d)), [0o700, 0o700]);

    // A key that is new makes what is cached so far useless.
    let history = env
        .blindhunk_home
        .join("data/roots/BH-ROOT-0000000000000000/history.sqlite");
    put(&history, "", 0o600);
    chmod(history.parent().unwrap(), 0o700);
    fs::remove_file(env.blindhunk_home.join("data/key")).unwrap();
    let listed = fixes(&env, &repo);
    assert_eq!(ids(&listed), ["store-dirs"]);
    assert!(field(&listed[0], "action").contains("reuse"), "{listed:?}");

    // A directory that is gone is made again.
    let (env, repo) = stored();
    fs::remove_dir_all(env.blindhunk_home.join("cache")).unwrap();
    assert_eq!(ids(&fixes(&env, &repo)), ["store-dirs"]);
}

#[test]
fn fix_leaves_the_journal_of_a_guessed_root_alone() {
    let env = Env::new();
    doctor_mixed(&env);
    let plain = env.root.path().join("plain");
    fs::create_dir(&plain).unwrap();
    unfinished(&env, &plain, &["--host", "agents-md"]);
    fs::write(plain.join(".git"), "garbage\n").unwrap();
    let before = manifest(&plain);
    let listed = fixes(&env, &plain);
    assert!(
        !ids(&listed).contains(&"install-repair-project"),
        "{listed:?}"
    );
    ok(&run(&env, &plain, &["doctor", "--fix", "--yes"]));
    assert_eq!(manifest(&plain), before);
}

#[test]
fn fix_yes_applies_nothing_that_it_cannot_show() {
    let (env, repo, db) = ac006();
    let before = [stable(&env.blindhunk_home), manifest(&repo)];
    let mut cmd = command(&env, &repo, &["doctor", "--fix", "--yes"]);
    cmd.stdout(fs::File::open("/dev/null").unwrap());
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("nothing was applied"), "{said}");
    assert_eq!([stable(&env.blindhunk_home), manifest(&repo)], before);
    assert_eq!(mode(&db), 0o644);
}

#[test]
fn a_json_fix_list_that_stderr_does_not_take_applies_nothing() {
    let (env, repo, db) = ac006();
    let before = [stable(&env.blindhunk_home), manifest(&repo)];
    let mut cmd = command(&env, &repo, &["doctor", "--fix", "--yes", "--json"]);
    // Open for reading only.
    cmd.stderr(fs::File::open("/dev/null").unwrap());
    let out = cmd.stdout(Stdio::piped()).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(mode(&db), 0o644);
    assert_eq!([stable(&env.blindhunk_home), manifest(&repo)], before);
}
