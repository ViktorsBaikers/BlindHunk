#![cfg(unix)]
//! `blindhunk init` (REQ-009, AC-010, DEC-020, DEC-033).

mod setup_support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Output, Stdio};

use serde_json::Value;
use setup_support::{Env, command, doctor_mixed, error_object, git, manifest, run};

const FILE: &str = ".blindhunk.toml";
const GIT: &str = "schema_version = 1\n";
const DIRECTORY: &str = "schema_version = 1\n\n[core]\nincremental = false\n";

fn ok(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("{e}: {bytes:?}"))
}

/// The error code of `init --yes --json` with `args`, and its message.
fn refused(env: &Env, cwd: &Path, args: &[&str]) -> (String, String) {
    let out = run(env, cwd, &[&["init", "--yes", "--json"], args].concat());
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let text = String::from_utf8(out.stderr).unwrap();
    let error = &json(text.lines().last().unwrap().as_bytes())["error"];
    let field = |name: &str| error[name].as_str().unwrap().to_owned();
    (field("code"), field("message"))
}

/// Every effective key with its value and origin.
fn keys(env: &Env, cwd: &Path) -> (Value, Vec<(String, String, String)>) {
    let shown = json(ok(&run(env, cwd, &["config", "explain", "--json"])).as_bytes());
    let text = |v: &Value| v.to_string();
    let keys = shown["keys"].as_array().unwrap().iter();
    let keys = keys
        .map(|k| (text(&k["key"]), text(&k["value"]), text(&k["origin"])))
        .collect();
    (shown["repo"].clone(), keys)
}

#[test]
fn init_dry_run_then_yes_then_output_exists() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let file = repo.join(FILE);
    let (_, before) = keys(&env, &repo);
    let tree = [manifest(&repo), manifest(&env.home)];
    for args in [
        &["init", "--dry-run"][..],
        &["init"],
        &["init", "--dry-run", "--yes"],
    ] {
        let text = ok(&run(&env, &repo, args));
        assert!(text.contains("schema_version = 1"), "{text}");
        assert!(
            text.ends_with("\nNOT APPLIED, rerun with --yes: blindhunk init --yes\n"),
            "{text}"
        );
    }
    assert_eq!([manifest(&repo), manifest(&env.home)], tree);
    assert!(!env.blindhunk_home.exists());

    let text = ok(&run(&env, &repo, &["init", "--yes"]));
    assert!(text.contains("approved"), "{text}");
    assert_eq!(fs::read_to_string(&file).unwrap(), GIT);
    let written = manifest(&repo);
    assert_eq!(written[Path::new(FILE)].1, 0o644);
    let mut others = written.clone();
    others.remove(Path::new(FILE));
    assert_eq!(others, tree[0], "init wrote something else");
    let (state, after) = keys(&env, &repo);
    assert_eq!(state["state"], "applied", "{state}");
    // It has the effect of no file.
    assert_eq!(after, before);

    let (code, message) = refused(&env, &repo, &[]);
    assert_eq!(code, "output_exists", "{message}");
    // A clone holds the committed file: it is approved, not moved aside.
    let out = run(&env, &repo, &["init", "--json"]);
    let remedy = error_object(&out.stderr)["error"]["remedy"].to_string();
    assert!(
        remedy.starts_with("\"run `blindhunk config approve` to use it"),
        "{remedy}"
    );
    assert_eq!(
        run(&env, &repo, &["init", "--dry-run"]).status.code(),
        Some(3)
    );
    assert_eq!(manifest(&repo), written);

    // Without a usable git the root is a guess: nothing is written (DEC-033).
    let env = Env::new();
    let repo = doctor_mixed(&env);
    fs::remove_file(env.bin.join("git")).unwrap();
    let tree = manifest(&repo);
    for args in [&[][..], &["--dry-run"]] {
        let (code, message) = refused(&env, &repo, args);
        assert_eq!(code, "git_failed", "{message}");
    }
    assert_eq!(manifest(&repo), tree);
    assert!(!env.blindhunk_home.exists());
}

#[test]
fn a_directory_root_gets_the_one_key_that_differs() {
    let env = Env::new();
    let plain = env.root.path().canonicalize().unwrap().join("plain");
    fs::create_dir(&plain).unwrap();
    let (_, before) = keys(&env, &plain);
    let shown = json(ok(&run(&env, &plain, &["init", "--yes", "--json"])).as_bytes());
    assert_eq!(shown["content"], DIRECTORY);
    assert_eq!(shown["applied"], true);
    assert_eq!(fs::read_to_string(plain.join(FILE)).unwrap(), DIRECTORY);
    let (state, after) = keys(&env, &plain);
    assert_eq!(state["digest"], shown["digest"], "{state}");
    assert_eq!(state["state"], "applied", "{state}");
    let changed: Vec<_> = after.iter().filter(|key| !before.contains(key)).collect();
    assert_eq!(changed.len(), 1, "{changed:?}");
    assert_eq!(changed[0].0, "\"core.incremental\"");
}

#[test]
fn init_refuses_before_it_writes() {
    // A file of the user that the proposal would have to loosen.
    let env = Env::new();
    let plain = env.root.path().canonicalize().unwrap().join("plain");
    fs::create_dir(&plain).unwrap();
    let user = env.blindhunk_home.join("config/config.toml");
    fs::create_dir_all(user.parent().unwrap()).unwrap();
    fs::write(&user, "schema_version = 1\n[core]\nincremental = true\n").unwrap();
    assert_eq!(refused(&env, &plain, &[]).0, "config_relaxation_refused");
    fs::write(&user, "nonsense").unwrap();
    assert_eq!(refused(&env, &plain, &[]).0, "config_invalid");
    fs::remove_file(&user).unwrap();
    assert_eq!(
        refused(&env, &plain, &["--policy", "absent"]).0,
        "config_invalid"
    );
    assert!(manifest(&plain).is_empty());

    // A data directory whose approvals no read would see, and one beside a leftover log.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let data = env.blindhunk_home.join("data");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("foreign"), "x").unwrap();
    let tree = [manifest(&repo), manifest(&data)];
    assert_eq!(refused(&env, &repo, &[]).0, "store_error");
    assert_eq!([manifest(&repo), manifest(&data)], tree);
    fs::remove_dir_all(&env.blindhunk_home).unwrap();
    let report = json(ok(&run(&env, &repo, &["doctor", "--json"])).as_bytes());
    let id = report["root"]["root_id"].as_str().unwrap();
    let dir = data.join("roots").join(id);
    ok(&run(
        &env,
        &repo,
        &["install", "--host", "agents-md", "--yes"],
    ));
    fs::remove_file(dir.join("setup.sqlite")).unwrap();
    fs::write(dir.join("setup.sqlite-wal"), "lost").unwrap();
    let tree = [manifest(&repo), manifest(&env.blindhunk_home)];
    assert_eq!(refused(&env, &repo, &[]).0, "store_error");
    assert_eq!([manifest(&repo), manifest(&env.blindhunk_home)], tree);

    // A link that leads nowhere is a file that is there.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let outside = env.root.path().join("outside.toml");
    symlink(&outside, repo.join(FILE)).unwrap();
    assert_eq!(refused(&env, &repo, &[]).0, "output_exists");
    assert!(!outside.exists() && !env.blindhunk_home.exists());
}

#[test]
fn a_preview_as_json_says_that_nothing_is_applied() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let report = json(ok(&run(&env, &repo, &["init", "--dry-run", "--json"])).as_bytes());
    assert_eq!(report["applied"], false, "{report}");
    assert!(!repo.join(FILE).exists());

    let policy = env.root.path().join("policy.toml");
    fs::write(&policy, "schema_version = 1\n").unwrap();
    let policy = format!("--policy={}", policy.display());
    let text = ok(&run(&env, &repo, &["init", &policy]));
    let last = format!("\nNOT APPLIED, rerun with --yes: blindhunk init {policy} --yes\n");
    assert!(text.ends_with(&last), "{text}");

    // Nothing is written that cannot be shown.
    let mut cmd = command(&env, &repo, &["init", "--yes"]);
    cmd.stdout(fs::File::open("/dev/null").unwrap());
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(!repo.join(FILE).exists());
}

#[test]
fn an_error_after_the_publish_says_that_the_file_is_written() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let mut cmd = command(&env, &repo, &["init", "--yes", "--json"]);
    cmd.stdout(fs::File::create("/dev/full").unwrap());
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(repo.join(FILE).exists());
    let error = error_object(&out.stderr)["error"].clone();
    let message = error["message"].to_string();
    assert!(message.contains("is written and approved"), "{message}");
    let remedy = error["remedy"].to_string();
    assert!(!remedy.contains("blindhunk init"), "{remedy}");
}

#[cfg(feature = "test-hooks")]
#[test]
fn a_mode_that_cannot_be_set_is_a_note_and_the_approval_follows() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let mut cmd = command(&env, &repo, &["init", "--yes", "--json"]);
    cmd.env("BLINDHUNK_TEST_CHMOD", format!("refused:{FILE}"));
    let report = json(ok(&cmd.output().unwrap()).as_bytes());
    assert_eq!(report["applied"], true, "{report}");
    let note = report["note"].as_str().unwrap_or_default();
    assert!(note.contains("0600"), "{report}");
    let shown = json(ok(&run(&env, &repo, &["config", "explain", "--json"])).as_bytes());
    assert!(shown.to_string().contains("applied"), "{shown}");

    // A file system that takes the change and ignores it, told as text.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let mut cmd = command(&env, &repo, &["init", "--yes"]);
    cmd.env("BLINDHUNK_TEST_CHMOD", format!("ignored:{FILE}"));
    let text = ok(&cmd.output().unwrap());
    let note = "\n  note: the file is written with mode 0600: ";
    assert!(text.contains(note), "{text}");
}

#[test]
fn an_approval_that_is_replaced_is_said_before_the_write() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = repo.with_file_name("linked");
    git(
        &env,
        &repo,
        &["worktree", "add", "-q", other.to_str().unwrap()],
    );
    fs::write(repo.join(FILE), "schema_version = 1\n\n[core]\n").unwrap();
    ok(&run(&env, &repo, &["config", "approve"]));
    let report = json(ok(&run(&env, &other, &["init", "--dry-run", "--json"])).as_bytes());
    let old = report["replaces"].as_str().unwrap_or_default().to_owned();
    assert!(!old.is_empty(), "{report}");
    let text = ok(&run(&env, &other, &["init", "--yes"]));
    let said = text.find("replaces the approval");
    let wrote = text.find("wrote and approved");
    assert!(said.is_some() && said < wrote, "{text}");
    assert!(text.contains(&old), "{text}");

    // An approval of the same content is not replaced.
    fs::remove_file(other.join(FILE)).unwrap();
    let again = ok(&run(&env, &other, &["init"]));
    assert!(!again.contains("replaces"), "{again}");
}

#[test]
fn an_approval_that_cannot_be_recorded_says_that_the_file_is_written() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = repo.with_file_name("linked");
    git(
        &env,
        &repo,
        &["worktree", "add", "-q", other.to_str().unwrap()],
    );
    fs::write(other.join(FILE), "schema_version = 1\n").unwrap();
    ok(&run(&env, &other, &["config", "approve"]));
    let report = json(ok(&run(&env, &repo, &["doctor", "--json"])).as_bytes());
    let id = report["root"]["root_id"].as_str().unwrap().to_owned();
    let dir = env.blindhunk_home.join("data/roots").join(id);
    // The journal reads, and refuses the write.
    let db = rusqlite::Connection::open(dir.join("setup.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER t BEFORE INSERT ON approvals BEGIN SELECT RAISE(ABORT, 'no'); END",
    )
    .unwrap();
    drop(db);
    let out = run(&env, &repo, &["init", "--yes", "--json"]);
    assert!(repo.join(FILE).exists(), "{out:?}");
    let message = error_object(&out.stderr)["error"]["message"].to_string();
    assert!(message.contains("is written but not approved"), "{message}");
}

#[test]
fn a_linked_or_odd_key_is_refused_before_the_file_is_written() {
    for linked in [true, false] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        ok(&run(&env, &repo, &["init", "--yes"]));
        fs::remove_file(repo.join(FILE)).unwrap();
        let key = env.blindhunk_home.join("data/key");
        let outside = env.root.path().join("outside");
        fs::rename(&key, &outside).unwrap();
        let way = if linked {
            symlink(&outside, &key).unwrap();
            "is a symlink; replace the link with the file that it leads to"
        } else {
            fs::create_dir(&key).unwrap();
            "is not a regular file; move it aside"
        };
        let (code, message) = refused(&env, &repo, &[]);
        assert_eq!(code, "store_error", "{message}");
        assert!(
            message.ends_with(&format!("{} {way}", key.display())),
            "{message}"
        );
        assert!(!repo.join(FILE).exists());
    }
}

#[test]
fn a_plan_that_stderr_does_not_take_writes_nothing() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let tree = manifest(&repo);
    let mut cmd = command(&env, &repo, &["init", "--yes", "--json"]);
    // Open for reading only.
    cmd.stderr(fs::File::open("/dev/null").unwrap());
    let out = cmd.stdout(Stdio::piped()).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(manifest(&repo), tree);
}
