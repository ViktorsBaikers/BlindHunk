#![cfg(unix)]
//! `blindhunk config explain|approve` (REQ-008): the approval of the repository file by its
//! digest and the explanation of every effective key.

mod setup_support;

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use blindhunk_cli::setup::config::KEYS;
use serde_json::{Value, json};
use setup_support::{BIN, Env, command, confine, doctor_mixed, git, manifest, run};

const EXPLAIN: &[&str] = &["config", "explain", "--json"];
const APPROVE: &[&str] = &["config", "approve", "--json"];
const UNTRUSTED: &str = "untrusted (not applied)";
const HINT: &str = "  check the file, then run `blindhunk config approve` to apply it\n";

fn repo_file(repo: &Path) -> PathBuf {
    repo.join(".blindhunk.toml")
}

/// `.blindhunk.toml` of `repo` with `body` below the schema version.
fn configure(repo: &Path, body: &str) {
    fs::write(repo_file(repo), format!("schema_version = 1\n{body}")).unwrap();
}

/// A `doctor-mixed` repository whose configuration holds `body`.
fn repo(env: &Env, body: &str) -> PathBuf {
    let repo = doctor_mixed(env);
    configure(&repo, body);
    repo
}

fn policy(env: &Env, body: &str) -> PathBuf {
    let path = env.root.path().join("policy.toml");
    fs::write(&path, format!("schema_version = 1\n{body}")).unwrap();
    path
}

fn user_config(env: &Env, body: &str) -> PathBuf {
    let dir = env.blindhunk_home.join("config");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    fs::write(&path, format!("schema_version = 1\n{body}")).unwrap();
    path
}

fn digest(path: &Path) -> String {
    blake3::hash(&fs::read(path).unwrap()).to_hex().to_string()
}

fn ok(out: Output) -> String {
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn json_of(env: &Env, cwd: &Path, args: &[&str]) -> Value {
    serde_json::from_str(&ok(run(env, cwd, args))).unwrap()
}

/// The error object of a command that printed nothing else and exited with `exit`.
fn error(out: Output, exit: i32, code: &str) -> Value {
    assert_eq!(out.status.code(), Some(exit), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let body: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(body["error"]["code"], code, "{body}");
    body["error"].clone()
}

fn message(error: &Value) -> &str {
    error["message"].as_str().unwrap()
}

fn key<'a>(explained: &'a Value, name: &str) -> &'a Value {
    let keys = explained["keys"].as_array().unwrap();
    keys.iter().find(|k| k["key"] == name).unwrap()
}

/// The repository state and the value and origin of `repair.max_iterations`.
fn iterations(env: &Env, repo: &Path) -> (String, i64, String) {
    let explained = json_of(env, repo, EXPLAIN);
    let row = key(&explained, "repair.max_iterations");
    (
        explained["repo"]["state"].as_str().unwrap().to_owned(),
        row["value"].as_i64().unwrap(),
        row["origin"].as_str().unwrap().to_owned(),
    )
}

fn state_of(state: &str, value: i64, origin: &str) -> (String, i64, String) {
    (state.to_owned(), value, origin.to_owned())
}

/// The whole `repo` object of `explain`, and every text line above its keys. The hint to approve
/// is there for an untrusted file without a reason only.
fn repo_is(env: &Env, repo: &Path, state: &str, reason: Option<&str>) {
    let file = repo_file(repo);
    let digest = (state != "absent").then(|| digest(&file));
    let explained = json_of(env, repo, EXPLAIN);
    let said = explained["repo"]["reason"].as_str();
    let expected = json!({"state": state, "path": file, "digest": digest, "reason": said});
    assert_eq!(explained["repo"], expected);
    assert_eq!(said.is_some(), reason.is_some(), "{explained}");
    assert!(
        said.unwrap_or_default()
            .contains(reason.unwrap_or_default()),
        "{explained}"
    );
    let mut head = format!("repo: {state}\n  file: {}\n", file.display());
    if let Some(digest) = &digest {
        head += &format!("  digest: {digest}\n");
    }
    match said {
        Some(said) => head += &format!("  reason: {said}\n"),
        None if state == UNTRUSTED => head += HINT,
        None => {}
    }
    let text = ok(run(env, repo, &["config", "explain"]));
    assert!(text.starts_with(&format!("{head}keys:\n  ")), "{text}");
}

#[test]
fn explain_lists_every_key_with_origin_path_digest_bound() {
    let env = Env::new();
    let repo = repo(&env, "[budgets]\ndeep_ms = 1000\n");
    let policy = policy(
        &env,
        "[repair]\nmax_iterations = 10\n[budgets]\nmax_workers = 2\ndeep_ms = 5000\n",
    );
    let user = user_config(&env, "[report]\nterminal = false\n");
    ok(run(&env, &repo, APPROVE));
    let with_policy = policy.to_str().unwrap();
    let explained = json_of(
        &env,
        &repo,
        &["config", "explain", "--policy", with_policy, "--json"],
    );

    let rows = explained["keys"].as_array().unwrap();
    let names: Vec<&str> = rows.iter().map(|k| k["key"].as_str().unwrap()).collect();
    assert_eq!(names, KEYS.iter().map(|k| k.name).collect::<Vec<_>>());
    for row in rows {
        let mut fields: Vec<&String> = row.as_object().unwrap().keys().collect();
        fields.sort();
        assert_eq!(
            fields,
            ["bounded_by", "digest", "key", "origin", "path", "value"],
            "{row}"
        );
    }
    let layered = |name, value: Value, origin: &str, path: &Path, by: Value| {
        let expected = json!({"key": name, "value": value, "origin": origin,
            "path": path, "digest": digest(path), "bounded_by": by});
        assert_eq!(key(&explained, name), &expected);
    };
    let builtin = |name, value: Value, by: Value| {
        let expected = json!({"key": name, "value": value, "origin": "builtin",
            "path": null, "digest": null, "bounded_by": by});
        assert_eq!(key(&explained, name), &expected);
    };
    layered(
        "budgets.deep_ms",
        json!(1000),
        "repo",
        &repo_file(&repo),
        json!("policy"),
    );
    layered(
        "budgets.max_workers",
        json!(2),
        "policy",
        &policy,
        json!(null),
    );
    layered("report.terminal", json!(false), "user", &user, json!(null));
    builtin("core.profile", json!("standard"), json!(null));
    builtin("core.telemetry", json!(false), json!("builtin"));
    // DEC-043: the policy only raises the ceiling.
    builtin("repair.max_iterations", json!(3), json!("policy"));
    let file = json!({"state": "applied", "path": repo_file(&repo),
        "digest": digest(&repo_file(&repo)), "reason": null});
    assert_eq!(explained["repo"], file);

    let text = ok(run(
        &env,
        &repo,
        &["config", "explain", "--policy", with_policy],
    ));
    let line = |name: &str| {
        let start = format!("  {name} = ");
        text.lines().find(|l| l.starts_with(&start)).unwrap()
    };
    for k in KEYS {
        line(k.name);
    }
    let from = |path: &Path| format!("file: {} digest: {}", path.display(), digest(path));
    for expected in [
        "  core.profile = standard [builtin]".to_owned(),
        "  core.telemetry = false [builtin], bounded by builtin".to_owned(),
        format!("  budgets.max_workers = 2 [policy] {}", from(&policy)),
        format!(
            "  budgets.deep_ms = 1000 [repo] {}, bounded by policy",
            from(&repo_file(&repo))
        ),
        format!("  report.terminal = false [user] {}", from(&user)),
        "  repair.max_iterations = 3 [builtin], bounded by policy: \
         the policy permits a looser value, so the built-in default stays"
            .to_owned(),
    ] {
        let name = expected.split_whitespace().next().unwrap();
        assert_eq!(line(name), expected);
    }
}

#[test]
fn explain_follows_approval_through_byte_change() {
    let env = Env::new();
    let repo = repo(&env, "[repair]\nmax_iterations = 1\n");
    let untrusted = state_of(UNTRUSTED, 3, "builtin");
    assert_eq!(iterations(&env, &repo), untrusted);
    repo_is(&env, &repo, UNTRUSTED, None);

    ok(run(&env, &repo, APPROVE));
    assert_eq!(iterations(&env, &repo), state_of("applied", 1, "repo"));
    repo_is(&env, &repo, "applied", None);

    configure(&repo, "[repair]\nmax_iterations = 2\n");
    assert_eq!(iterations(&env, &repo), untrusted);
    // The approval is of the bytes: the approved ones are applied again.
    configure(&repo, "[repair]\nmax_iterations = 1\n");
    assert_eq!(iterations(&env, &repo), state_of("applied", 1, "repo"));
    fs::remove_file(repo_file(&repo)).unwrap();
    assert_eq!(iterations(&env, &repo), state_of("absent", 3, "builtin"));
    repo_is(&env, &repo, "absent", None);
}

/// `config approve` in `repo` fails with `code`, naming the command, and creates no store.
fn refused(env: &Env, repo: &Path, code: &str) -> String {
    let error = error(run(env, repo, APPROVE), 3, code);
    let remedy = error["remedy"].as_str().unwrap();
    assert!(remedy.contains("`blindhunk config approve`"), "{remedy}");
    assert!(!env.blindhunk_home.join("data").exists(), "{error}");
    assert!(!env.blindhunk_home.join("cache").exists(), "{error}");
    message(&error).to_owned()
}

#[test]
fn approve_writes_only_the_store() {
    let env = Env::new();
    let repo = repo(&env, "[repair]\nmax_iterations = 1\n");
    let before = (manifest(&repo), manifest(&env.home));
    let approved = json_of(&env, &repo, APPROVE);
    let file = repo_file(&repo);
    assert_eq!(approved, json!({"path": file, "digest": digest(&file)}));
    assert_eq!((manifest(&repo), manifest(&env.home)), before);
    assert!(env.blindhunk_home.join("data").is_dir());
    let text = ok(run(&env, &repo, &["config", "approve"]));
    for needle in [file.to_str().unwrap(), &digest(&file), "approved"] {
        assert!(text.contains(needle), "{text}");
    }

    // A file that does not load is never approved, and no store appears.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let message = refused(&env, &repo, "io_error");
    assert!(message.contains(".blindhunk.toml"), "{message}");
    configure(&repo, "[quality]\nfoo = true\n");
    let message = refused(&env, &repo, "config_invalid");
    assert!(message.contains("`quality.foo`"), "{message}");
    configure(&repo, "[core]\ntelemetry = true\n");
    refused(&env, &repo, "config_forbidden");
    fs::rename(repo_file(&repo), env.root.path().join("elsewhere.toml")).unwrap();
    symlink(env.root.path().join("elsewhere.toml"), repo_file(&repo)).unwrap();
    refused(&env, &repo, "config_invalid");

    // DEC-033: without git the root of a repository would be a guess.
    let env = Env::new();
    let repo = self::repo(&env, "");
    fs::remove_file(env.bin.join("git")).unwrap();
    let message = refused(&env, &repo, "git_failed");
    let dot_git = repo.join(".git");
    assert!(message.contains(dot_git.to_str().unwrap()), "{message}");
}

/// The message of `config approve` in a directory whose `.git` file names `gitdir`.
fn gitdir_refused(gitdir: &str) -> String {
    let env = Env::new();
    let dir = env.root.path().join("odd\u{1b}[31m");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join(".git"), format!("gitdir: {gitdir}\n")).unwrap();
    configure(&dir, "");
    let message = refused(&env, &dir, "git_failed");
    assert!(!message.contains('\u{1b}'), "{message:?}");
    assert!(message.contains("/odd\\u{1b}[31m/.git`: "), "{message}");
    message
}

#[test]
fn text_of_git_is_bounded_and_escaped() {
    let long = gitdir_refused(&format!("/{}", "x".repeat(900)));
    assert!(long.contains("not a git repository: /xxxx"), "{long}");
    assert!(long.ends_with("x...") && long.len() < 800, "{long}");
    let short = gitdir_refused("/y");
    assert!(short.ends_with("not a git repository: /y"), "{short}");
    let turned = gitdir_refused("/y\u{202e}z");
    assert!(turned.ends_with("/y\\u{202e}z"), "{turned:?}");
}

#[test]
fn relaxation_refused_exit_three_names_layers_and_remedy() {
    let env = Env::new();
    let repo = repo(&env, "[repair]\nmax_iterations = 5\n");
    let policy = policy(&env, "[repair]\nmax_iterations = 3\n");
    let with_policy = [
        "config",
        "explain",
        "--policy",
        policy.to_str().unwrap(),
        "--json",
    ];
    // Unapproved, the repository file is not applied, so it loosens nothing.
    assert_eq!(
        json_of(&env, &repo, &with_policy)["repo"]["state"],
        UNTRUSTED
    );
    ok(run(&env, &repo, APPROVE));
    let refusal = |args: &[&str], words: &[&str]| {
        let error = error(run(&env, &repo, args), 3, "config_relaxation_refused");
        for word in words {
            assert!(message(&error).contains(word), "{error}");
        }
        let remedy = error["remedy"].as_str().unwrap();
        // The rerun is of the run that was refused, with its policy.
        let flag = if args.contains(&"--policy") {
            format!(" --policy={}", policy.display())
        } else {
            String::new()
        };
        let rerun = format!("`blindhunk config explain{flag}`");
        assert!(remedy.contains(&rerun), "{remedy}");
    };
    refusal(
        &with_policy,
        &["`repair.max_iterations`", "repo layer", "policy layer"],
    );

    configure(&repo, "[repair]\nmax_iterations = 1\n");
    ok(run(&env, &repo, APPROVE));
    user_config(&env, "[repair]\nmax_iterations = 2\n");
    refusal(EXPLAIN, &["user layer", "repo layer"]);
}

#[test]
fn explain_on_absent_store_leaves_it_absent() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let before = manifest(env.root.path());
    assert_eq!(json_of(&env, &repo, EXPLAIN)["repo"]["state"], "absent");
    assert_eq!(manifest(env.root.path()), before);
    configure(&repo, "");
    let before = manifest(env.root.path());
    assert_eq!(json_of(&env, &repo, EXPLAIN)["repo"]["state"], UNTRUSTED);
    assert_eq!(manifest(env.root.path()), before);
    assert!(!env.blindhunk_home.exists());
    // Nor does it write to a store that is there.
    ok(run(&env, &repo, APPROVE));
    let db = setup_db(&env);
    let data = env.blindhunk_home.join("data");
    let dirs = [
        data.clone(),
        data.join("roots"),
        db.parent().unwrap().to_owned(),
    ];
    let modes = dirs.iter().map(|d| (d, 0o755)).chain([(&db, 0o644)]);
    for (path, mode) in modes {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    let before = manifest(env.root.path());
    assert_eq!(json_of(&env, &repo, EXPLAIN)["repo"]["state"], "applied");
    assert_eq!(manifest(env.root.path()), before);
}

/// The setup database of the only root in the store.
fn setup_db(env: &Env) -> PathBuf {
    let roots = env.blindhunk_home.join("data/roots");
    let mut all = fs::read_dir(roots).unwrap();
    let root = all.next().unwrap().unwrap().path();
    assert!(all.next().is_none());
    root.join("setup.sqlite")
}

#[test]
fn approvals_that_cannot_be_read_leave_the_file_untrusted_with_the_reason() {
    let env = Env::new();
    let repo = repo(&env, "[repair]\nmax_iterations = 1\n");
    ok(run(&env, &repo, APPROVE));
    let db = setup_db(&env);
    let untrusted_because = |why: &str| {
        let explained = json_of(&env, &repo, EXPLAIN);
        assert_eq!(explained["repo"]["state"], UNTRUSTED, "{explained}");
        let reason = explained["repo"]["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        assert_eq!(key(&explained, "repair.max_iterations")["value"], 3);
        repo_is(&env, &repo, UNTRUSTED, Some(why));
    };
    rusqlite::Connection::open(&db)
        .unwrap()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    untrusted_because("upgrade blindhunk");
    fs::write(&db, "not a database").unwrap();
    untrusted_because("unreadable");
    fs::remove_file(repo_file(&repo)).unwrap();
    repo_is(&env, &repo, "absent", Some("unreadable"));
}

#[test]
fn an_invalid_repository_file_fails_explain() {
    let env = Env::new();
    let repo = repo(&env, "[integration]\nscope = \"user\"\n");
    let invalid = error(run(&env, &repo, EXPLAIN), 3, "config_invalid");
    assert!(
        message(&invalid).contains("`integration.scope`"),
        "{invalid}"
    );
    configure(&repo, "[core]\ntelemetry = true\n");
    let forbidden = error(run(&env, &repo, EXPLAIN), 3, "config_forbidden");
    assert!(
        message(&forbidden).contains("`core.telemetry`"),
        "{forbidden}"
    );
}

#[test]
fn every_error_names_its_command() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let named = |args: &[&str], exit, code: &str| {
        let error = error(run(&env, &repo, args), exit, code);
        let remedy = error["remedy"].as_str().unwrap();
        let flag = match args {
            [_, _, "--policy", policy, ..] => format!(" --policy={policy}"),
            _ => String::new(),
        };
        let command = format!("`blindhunk config {}{flag}`", args[1]);
        assert!(remedy.contains(&command), "{code}: {remedy}");
    };
    // The policy that was asked for, and a user file that cannot be read, are never skipped.
    named(
        &["config", "explain", "--policy", "none.toml", "--json"],
        3,
        "config_invalid",
    );
    fs::create_dir(&env.blindhunk_home).unwrap();
    fs::write(env.blindhunk_home.join("config"), "").unwrap();
    named(EXPLAIN, 3, "io_error");
    named(APPROVE, 3, "io_error");

    fs::remove_dir_all(&env.blindhunk_home).unwrap();
    fs::write(&env.blindhunk_home, "").unwrap();
    configure(&repo, "");
    named(EXPLAIN, 3, "store_error");
    named(APPROVE, 3, "store_error");

    fs::remove_file(&env.blindhunk_home).unwrap();
    ok(run(&env, &repo, APPROVE));
    let held = rusqlite::Connection::open(setup_db(&env)).unwrap();
    held.execute_batch("BEGIN IMMEDIATE").unwrap();
    named(APPROVE, 2, "store_busy");
}

#[test]
fn global_flags_after_the_action_are_accepted() {
    let env = Env::new();
    let repo = repo(&env, "");
    let policy = policy(&env, "");
    let policy = policy.to_str().unwrap();
    for args in [
        &["config", "explain", "--policy", policy, "--json"][..],
        &["config", "explain", "--policy", policy, "--no-color"],
        &["config", "explain", "--format", "json"],
        APPROVE,
        &["config", "approve", "--no-color"],
        &["config", "approve", "--format", "json"],
    ] {
        ok(run(&env, &repo, args));
    }
}

/// The approval belongs to the root ID: a linked worktree shares it, a second clone does not.
#[test]
fn an_approval_belongs_to_the_root_id() {
    let env = Env::new();
    let repo = repo(&env, "[repair]\nmax_iterations = 1\n");
    git(&env, &repo, &["add", ".blindhunk.toml"]);
    git(&env, &repo, &["commit", "-q", "-m", "config"]);
    let at = env.root.path().canonicalize().unwrap();
    let (linked, clone) = (at.join("linked"), at.join("clone"));
    let path = |p: &Path| p.to_str().unwrap().to_owned();
    git(
        &env,
        &repo,
        &["worktree", "add", "-q", "-b", "other", &path(&linked)],
    );
    git(&env, &at, &["clone", "-q", &path(&repo), &path(&clone)]);
    ok(run(&env, &repo, APPROVE));
    assert_eq!(iterations(&env, &linked), state_of("applied", 1, "repo"));
    assert_eq!(iterations(&env, &clone), state_of(UNTRUSTED, 3, "builtin"));
}

/// A guessed root is said in every state, and no approval is advised: it would fail.
#[test]
fn explain_says_why_the_root_is_unsure() {
    let env = Env::new();
    let repo = repo(&env, "[repair]\nmax_iterations = 1\n");
    let sub = repo.join("packages/a");
    ok(run(&env, &repo, APPROVE));
    git(&env, &repo, &["config", "core.bare", "true"]);
    let no_work_tree = "git finds no work tree at";
    repo_is(&env, &repo, UNTRUSTED, Some(no_work_tree));
    fs::remove_file(env.bin.join("git")).unwrap();
    repo_is(&env, &repo, UNTRUSTED, Some("has no usable git"));
    let explained = json_of(&env, &sub, EXPLAIN);
    assert_eq!(explained["repo"]["state"], "absent");
    let reason = explained["repo"]["reason"].as_str().unwrap();
    let dot_git = repo.join(".git");
    assert!(reason.contains(dot_git.to_str().unwrap()), "{reason}");
    let text = ok(run(&env, &sub, &["config", "explain"]));
    assert!(text.contains(&format!("\n  reason: {reason}\n")), "{text}");
    assert!(!text.contains("config approve"), "{text}");
    // Text mode shows nothing to approve before it refuses.
    let out = run(&env, &repo, &["config", "approve"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
}

/// Replaces the `git` of `env` by a script. A child writes it, so that no descriptor of this
/// process is open for writing when another test forks.
fn git_script(env: &Env, body: impl Fn(&str) -> String) {
    let git = env.bin.join("git");
    let real = git.canonicalize().unwrap();
    fs::remove_file(&git).unwrap();
    let script = body(real.to_str().unwrap());
    let written = Command::new("/bin/sh")
        .args(["-c", "printf '%s' \"$1\" > \"$0\" && /bin/chmod 755 \"$0\""])
        .arg(&git)
        .arg(script)
        .status()
        .unwrap();
    assert!(written.success());
}

#[test]
fn a_checkout_of_another_owner_gets_its_own_remedy() {
    let env = Env::new();
    let repo = repo(&env, "");
    git_script(&env, |real| {
        format!("#!/bin/sh\nGIT_TEST_ASSUME_DIFFERENT_OWNER=1 exec '{real}' \"$@\"\n")
    });
    for args in [EXPLAIN, APPROVE] {
        let error = error(run(&env, &repo, args), 3, "git_failed");
        assert!(message(&error).contains("dubious ownership"), "{error}");
        assert_eq!(
            error["remedy"],
            "run blindhunk as the owner of the checkout, or give the checkout to the user who \
             runs it; blindhunk does not read `safe.directory`"
        );
    }
    assert!(!env.blindhunk_home.exists());
}

/// A device that takes no byte; `None` says that the check did not run.
fn full_device() -> Option<fs::File> {
    let full = fs::OpenOptions::new().write(true).open("/dev/full").ok();
    if full.is_none() {
        let _ = writeln!(std::io::stderr(), "NOT-RUN: no /dev/full");
    }
    full
}

#[test]
fn an_approval_that_cannot_be_shown_is_not_recorded() {
    let env = Env::new();
    let repo = repo(&env, "[repair]\nmax_iterations = 1\n");
    let text_to = |stdout: std::process::Stdio| {
        let mut approve = command(&env, &repo, &["config", "approve"]);
        let out = approve.stdout(stdout).output().unwrap();
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        for word in [
            "nothing was approved",
            "make standard output writable, then rerun `blindhunk config approve`",
        ] {
            assert!(err.contains(word), "{err}");
        }
        assert!(!env.blindhunk_home.exists(), "{err}");
    };
    let (reader, closed) = std::io::pipe().unwrap();
    drop(reader);
    text_to(closed.into());
    // Open for reading only: Rust's `stdout` reports such a write as done.
    let read_only = || fs::File::open("/dev/null").unwrap();
    text_to(read_only().into());
    let mut json = command(&env, &repo, APPROVE);
    let failed = error(json.stdout(read_only()).output().unwrap(), 3, "io_error");
    assert!(
        message(&failed).contains("nothing was approved"),
        "{failed}"
    );
    assert!(!env.blindhunk_home.exists(), "{failed}");
    let Some(full) = full_device() else { return };
    text_to(full.into());
    // JSON is written after the record, and the failure says so.
    let json_to_full = |args| {
        let mut run = command(&env, &repo, args);
        run.stdout(full_device().unwrap()).output().unwrap()
    };
    let failed = error(json_to_full(APPROVE), 3, "io_error");
    assert!(
        message(&failed).starts_with("the approval is recorded, but cannot write"),
        "{failed}"
    );
    assert_eq!(iterations(&env, &repo).0, "applied");
    let failed = error(json_to_full(EXPLAIN), 3, "io_error");
    assert!(message(&failed).starts_with("cannot write"), "{failed}");
    // Open for reading and writing, as a terminal is.
    let path = env.root.path().join("shown");
    let both = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    let mut approve = command(&env, &repo, &["config", "approve"]);
    ok(approve.stdout(both).output().unwrap());
    let shown = fs::read_to_string(&path).unwrap();
    assert!(shown.starts_with("approving "), "{shown}");
}

/// What `explain` cannot read the approvals from is named, and `approve` writes nothing there.
#[test]
fn a_data_directory_that_is_not_ours_is_named_and_gets_no_approval() {
    let env = Env::new();
    let repo = repo(&env, "");
    fs::create_dir(&env.blindhunk_home).unwrap();
    let data = env.blindhunk_home.join("data");
    let other = env.root.path().join("other");
    let refused = |why: &str| {
        repo_is(&env, &repo, UNTRUSTED, Some(why));
        let before = manifest(env.root.path());
        let out = run(&env, &repo, &["config", "approve"]);
        assert!(out.stdout.is_empty(), "{out:?}");
        let error = error(run(&env, &repo, APPROVE), 3, "store_error");
        assert!(message(&error).contains(why), "{error}");
        assert_eq!(manifest(env.root.path()), before);
    };
    fs::create_dir(&other).unwrap();
    symlink(&other, &data).unwrap();
    refused("data is a symlink");
    fs::remove_file(&data).unwrap();
    fs::create_dir(&data).unwrap();
    fs::write(data.join(".blindhunk-store"), "another program\n").unwrap();
    refused("data has a .blindhunk-store marker with other content");
    // The reason stands without a repository file, too.
    fs::remove_file(repo_file(&repo)).unwrap();
    repo_is(&env, &repo, "absent", Some("marker with other content"));
}

#[test]
fn a_busy_setup_database_leaves_the_file_untrusted() {
    let env = Env::new();
    let repo = repo(&env, "[repair]\nmax_iterations = 1\n");
    ok(run(&env, &repo, APPROVE));
    let held = rusqlite::Connection::open(setup_db(&env)).unwrap();
    // Read first, so that the `-shm` is there; then take the database alone.
    held.execute_batch(
        "SELECT count(*) FROM approvals; PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; \
         UPDATE approvals SET approved_at = approved_at; COMMIT",
    )
    .unwrap();
    repo_is(
        &env,
        &repo,
        UNTRUSTED,
        Some("locked by another blindhunk process"),
    );
    let busy = error(run(&env, &repo, APPROVE), 2, "store_busy");
    let remedy = busy["remedy"].as_str().unwrap();
    assert!(remedy.contains("`blindhunk config approve`"), "{remedy}");
    fs::remove_file(repo_file(&repo)).unwrap();
    let locked = "locked by another blindhunk process";
    repo_is(&env, &repo, "absent", Some(locked));
}

#[test]
fn a_remedy_says_what_to_do_with_a_file_without_a_key() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let remedy = |args, code| {
        let error = error(run(&env, &repo, args), 3, code);
        error["remedy"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        remedy(APPROVE, "io_error"),
        "run `blindhunk init` to propose one, or write the file, then rerun \
         `blindhunk config approve`"
    );
    let fix = |command: &str| {
        format!("fix the file named in the message, then rerun `blindhunk {command}`")
    };
    let no_policy = &["config", "explain", "--policy", "none.toml", "--json"];
    assert_eq!(
        remedy(no_policy, "config_invalid"),
        fix("config explain --policy=none.toml")
    );
    symlink("nowhere", repo_file(&repo)).unwrap();
    assert_eq!(remedy(APPROVE, "config_invalid"), fix("config approve"));
    assert_eq!(remedy(EXPLAIN, "config_invalid"), fix("config explain"));
    // A key that the message names is still what has to be fixed.
    fs::remove_file(repo_file(&repo)).unwrap();
    configure(&repo, "[quality]\nfoo = true\n");
    for args in [APPROVE, EXPLAIN] {
        assert!(remedy(args, "config_invalid").starts_with("fix the key named"));
    }
}

#[test]
fn a_git_error_ends_both_commands_with_git_failed() {
    let env = Env::new();
    let repo = repo(&env, "");
    let elsewhere = env.home.to_str().unwrap();
    git(&env, &repo, &["config", "core.worktree", elsewhere]);
    for args in [EXPLAIN, APPROVE] {
        let error = error(run(&env, &repo, args), 3, "git_failed");
        assert!(message(&error).contains("core.worktree"), "{error}");
        let remedy = error["remedy"].as_str().unwrap();
        let command = format!("`blindhunk config {}`", args[1]);
        assert!(remedy.contains(&command), "{remedy}");
    }
    assert!(!env.blindhunk_home.exists());
}

#[test]
fn a_current_directory_that_is_gone_is_an_io_error() {
    let env = Env::new();
    for args in [EXPLAIN, APPROVE] {
        fs::create_dir_all(env.root.path().join("gone")).unwrap();
        let mut sh = Command::new("/bin/sh");
        sh.args([
            "-c",
            "cd gone && /bin/rmdir ../gone && exec \"$0\" \"$@\"",
            BIN,
        ])
        .args(args);
        let out = confine(&env, env.root.path(), &mut sh).output().unwrap();
        let error = error(out, 3, "io_error");
        assert!(message(&error).contains("current directory"), "{error}");
    }
}

#[test]
fn text_output_and_error_messages_escape_every_path() {
    let mut env = Env::new();
    env.blindhunk_home = env.root.path().join("store\u{1b}[1m");
    let made = repo(&env, "[repair]\nmax_iterations = 1\n");
    let repo = env.root.path().join("odd\u{1b}[31m\n");
    fs::rename(made, &repo).unwrap();
    let clean = |text: &str| {
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(text.contains("\\u{1b}["), "{text:?}");
    };
    let explain = || {
        let text = ok(run(&env, &repo, &["config", "explain"]));
        clean(&text);
        text
    };
    let failed = |args: &[&str], code| {
        let error = error(run(&env, &repo, args), 3, code);
        clean(message(&error));
    };
    let approved = ok(run(&env, &repo, &["config", "approve"]));
    clean(&approved);
    assert_eq!(approved.lines().count(), 3, "{approved}");
    explain();
    let file = repo.join(".blindhunk.toml");
    let body = fs::read(&file).unwrap();
    fs::remove_file(&file).unwrap();
    failed(APPROVE, "io_error");
    fs::write(&file, body).unwrap();
    if let Some(full) = full_device() {
        let mut approve = command(&env, &repo, &["config", "approve"]);
        let out = approve.stdout(full).output().unwrap();
        clean(&String::from_utf8(out.stderr).unwrap());
    }
    fs::write(setup_db(&env), "not a database").unwrap();
    assert!(explain().contains("\n  reason: "));
    let data = env.blindhunk_home.join("data");
    let moved = env.root.path().join("moved");
    fs::rename(&data, &moved).unwrap();
    symlink(&moved, &data).unwrap();
    assert!(explain().contains("is a symlink"));
    failed(APPROVE, "store_error");
    fs::remove_dir_all(&env.blindhunk_home).unwrap();
    fs::write(&env.blindhunk_home, "").unwrap();
    failed(EXPLAIN, "store_error");
    fs::remove_file(env.bin.join("git")).unwrap();
    fs::remove_file(&env.blindhunk_home).unwrap();
    assert!(explain().contains("has no usable git"));
    failed(APPROVE, "git_failed");
}

#[test]
fn a_linked_directory_inside_the_store_is_named() {
    let env = Env::new();
    let repo = repo(&env, "[repair]\nmax_iterations = 1\n");
    ok(run(&env, &repo, APPROVE));
    let own = setup_db(&env).parent().unwrap().to_owned();
    let roots = own.parent().unwrap();
    let moved = env.root.path().join("moved");
    for dir in [roots, &own] {
        fs::rename(dir, &moved).unwrap();
        symlink(&moved, dir).unwrap();
        let why = format!("{} is a symlink", dir.display());
        repo_is(&env, &repo, UNTRUSTED, Some(&why));
        fs::remove_file(dir).unwrap();
        fs::rename(&moved, dir).unwrap();
    }
    fs::rename(&own, &moved).unwrap();
    fs::write(&own, "").unwrap();
    let why = format!("{} is not a directory", own.display());
    repo_is(&env, &repo, UNTRUSTED, Some(&why));
    fs::remove_file(repo_file(&repo)).unwrap();
    repo_is(&env, &repo, "absent", Some(&why));
    fs::set_permissions(roots, fs::Permissions::from_mode(0o600)).unwrap();
    if fs::symlink_metadata(&own).is_ok() {
        let _ = writeln!(
            std::io::stderr(),
            "NOT-RUN: a 0600 directory is searched here"
        );
    } else {
        let why = format!("{} cannot be examined", own.display());
        repo_is(&env, &repo, "absent", Some(&why));
    }
    fs::set_permissions(roots, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_marker_that_cannot_be_examined_gets_no_approval() {
    let env = Env::new();
    let repo = repo(&env, "");
    let data = env.blindhunk_home.join("data");
    let marker = data.join(".blindhunk-store");
    let mode = |mode| fs::set_permissions(&data, fs::Permissions::from_mode(mode)).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::write(&marker, "another program\n").unwrap();
    mode(0o700);
    let before = manifest(env.root.path());
    mode(0o600);
    if fs::symlink_metadata(&marker).is_ok() {
        let _ = writeln!(
            std::io::stderr(),
            "NOT-RUN: a 0600 directory is searched here"
        );
        mode(0o700);
        return;
    }
    let out = run(&env, &repo, &["config", "approve"]);
    assert!(out.stdout.is_empty(), "{out:?}");
    let error = error(run(&env, &repo, APPROVE), 3, "store_error");
    assert!(message(&error).contains("/data "), "{error}");
    assert_eq!(
        fs::metadata(&data).unwrap().permissions().mode() & 0o777,
        0o600
    );
    mode(0o700);
    assert_eq!(manifest(env.root.path()), before);
}

/// The reason names every top directory that is not ours, after an unsure root and before the
/// approvals.
#[test]
fn a_reason_names_the_root_then_the_store_then_the_approvals() {
    let env = Env::new();
    let repo = repo(&env, "[repair]\nmax_iterations = 1\n");
    ok(run(&env, &repo, APPROVE));
    let db = setup_db(&env);
    let foreign = |dir: &str| {
        let dir = env.blindhunk_home.join(dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".blindhunk-store"), "another program\n").unwrap();
    };
    let cache = "cache has a .blindhunk-store marker with other content";
    foreign("cache");
    repo_is(&env, &repo, "applied", Some(cache));
    fs::write(&db, "not a database").unwrap();
    repo_is(&env, &repo, UNTRUSTED, Some(cache));
    foreign("data");
    let explained = json_of(&env, &repo, EXPLAIN);
    let reason = explained["repo"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("data has a .blindhunk-store marker with other content"),
        "{reason}"
    );
    assert!(reason.contains(cache), "{reason}");
    fs::remove_file(repo_file(&repo)).unwrap();
    repo_is(&env, &repo, "absent", Some(cache));
    fs::remove_file(env.bin.join("git")).unwrap();
    repo_is(&env, &repo, "absent", Some("has no usable git"));
}

#[test]
fn the_work_tree_that_git_names_is_bounded_and_escaped() {
    let env = Env::new();
    let repo = repo(&env, "");
    let refused = |elsewhere: PathBuf| {
        fs::create_dir_all(&elsewhere).unwrap();
        let elsewhere = elsewhere.to_str().unwrap();
        git(&env, &repo, &["config", "core.worktree", elsewhere]);
        message(&error(run(&env, &repo, APPROVE), 3, "git_failed")).to_owned()
    };
    let hostile = refused(env.root.path().join("else\u{1b}[31m"));
    assert!(!hostile.contains('\u{1b}'), "{hostile:?}");
    assert!(hostile.contains("else\\u{1b}[31m"), "{hostile}");
    let deep = ["a", "b", "c"].map(|c| c.repeat(200)).join("/");
    let long = refused(env.root.path().join(deep));
    assert!(long.ends_with("...") && long.len() < 800, "{long}");
}

#[test]
fn a_log_beside_no_database_is_neither_written_over_nor_passed_over() {
    let env = Env::new();
    let repo = repo(&env, "[repair]\nmax_iterations = 1\n");
    ok(run(&env, &repo, APPROVE));
    let roots = env.blindhunk_home.join("data/roots");
    let root = fs::read_dir(&roots)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let db = root.join("setup.sqlite");
    let log = root.join("setup.sqlite-wal");
    for emptied in [true, false] {
        for name in ["setup.sqlite-wal", "setup.sqlite-shm"] {
            let _ = fs::remove_file(root.join(name));
        }
        if emptied {
            fs::write(&db, "").unwrap();
        } else {
            fs::remove_file(&db).unwrap();
        }
        fs::write(&log, "kept").unwrap();
        let refusal = error(run(&env, &repo, APPROVE), 3, "store_error");
        assert!(
            message(&refusal).contains("-wal is left beside"),
            "{refusal}"
        );
        let remedy = refusal["remedy"].as_str().unwrap();
        assert!(
            remedy.contains("keep it") && remedy.contains("`blindhunk config approve`"),
            "{refusal}"
        );
        let explained = json_of(&env, &repo, EXPLAIN);
        let reason = explained["repo"]["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("-wal is left beside"), "{explained}");
        assert_eq!(fs::read(&log).unwrap(), b"kept", "{emptied}");
        assert_eq!(db.exists(), emptied);
    }
}

#[test]
fn a_linked_key_is_refused_and_its_target_left_as_it_was() {
    let env = Env::new();
    let repo = repo(&env, "");
    ok(run(&env, &repo, APPROVE));
    let key = env.blindhunk_home.join("data/key");
    let outside = env.root.path().join("outside");
    fs::rename(&key, &outside).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
    symlink(&outside, &key).unwrap();
    let before = manifest(env.root.path());
    let refusal = error(run(&env, &repo, APPROVE), 3, "store_error");
    let want = format!(
        "{} is a symlink; replace the link with the file that it leads to",
        key.display()
    );
    assert!(message(&refusal).ends_with(&want), "{refusal}");
    assert_eq!(manifest(env.root.path()), before);
}

#[test]
fn the_json_of_approve_and_explain_holds_no_raw_control_character_of_a_path() {
    let env = Env::new();
    let dir = env
        .root
        .path()
        .canonicalize()
        .unwrap()
        .join("a\u{202e}b\u{1b}c");
    fs::create_dir(&dir).unwrap();
    git(&env, &dir, &["init", "-q"]);
    configure(&dir, "[integration]\nhooks = false\n");
    for args in [APPROVE, EXPLAIN] {
        let text = json_of(&env, &dir, args).to_string();
        assert!(!text.contains(['\u{202e}', '\u{1b}']), "{args:?}: {text}");
        assert!(!text.contains("\\u001b"), "{text}");
    }
}
