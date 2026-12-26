#![cfg(all(unix, feature = "test-hooks"))]
//! `blindhunk install`: the plan, the scope guard and the journaled apply (REQ-011..REQ-019).

mod setup_support;

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use blindhunk_cli::setup::block;
use blindhunk_cli::setup::registry::Format;
use blindhunk_repo::store::setup::{InstallLock, SetupScope, TxnKind};
use blindhunk_repo::store::{Location, Store};
use rusqlite::Connection;
use serde_json::{Value, json};
use setup_support::{
    Env, command, copy_fixture, doctor_mixed, error_object, git, manifest, only_plan,
    outside_regions, run,
};

const HOSTS: &str = "agents-md,fixture-toml,fixture-json";
const ALL: &[&str] = &["install", "--host", HOSTS, "--json"];
const APPLY: &[&str] = &["install", "--host", HOSTS, "--yes", "--json"];
const AGENTS: &str = "AGENTS.md";
const TOML: &str = ".fixturehost/settings.toml";
const JSON: &str = ".fixturehost/blindhunk.json";
const USER_TOML: &str = "# mine\nmodel = \"m\"\n\n[editor]\ntab_width = 4\n";

fn ok(out: Output) -> String {
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    only_plan(&out);
    String::from_utf8(out.stdout).unwrap()
}

fn plan(out: Output) -> Value {
    serde_json::from_str(&ok(out)).unwrap()
}

/// The error object of a command that exited with `exit`.
fn error(out: &Output, exit: i32, code: &str) -> Value {
    assert_eq!(out.status.code(), Some(exit), "{out:?}");
    let body = error_object(&out.stderr);
    assert_eq!(body["error"]["code"], code, "{body}");
    body["error"].clone()
}

/// The error of a refusal: nothing on stdout, and a remedy that names the command.
fn refused(env: &Env, cwd: &Path, args: &[&str], code: &str) -> Value {
    let out = run(env, cwd, args);
    assert!(out.stdout.is_empty(), "{out:?}");
    let error = error(&out, if code == "store_busy" { 2 } else { 3 }, code);
    assert!(
        text(&error, "remedy").contains("`blindhunk install"),
        "{error}"
    );
    error
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key}: {value}"))
}

/// The action of `plan` on the file that ends in `rel`.
fn action<'a>(plan: &'a Value, rel: &str) -> &'a Value {
    let actions = plan["actions"].as_array().unwrap();
    let found = actions.iter().find(|a| text(a, "path").ends_with(rel));
    found.unwrap_or_else(|| panic!("{rel}: {plan}"))
}

fn kinds(plan: &Value) -> Vec<&str> {
    let actions = plan["actions"].as_array().unwrap();
    actions.iter().map(|a| text(a, "action")).collect()
}

fn read(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap()
}

fn digest(path: &Path) -> String {
    blake3::hash(&read(path)).to_hex().to_string()
}

fn put(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().mode() & 0o7777
}

/// Restores modes also when the test fails.
struct Modes(Vec<(PathBuf, u32)>);

impl Drop for Modes {
    fn drop(&mut self) {
        for (path, mode) in self.0.iter().rev() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(*mode));
        }
    }
}

fn closed(dir: &Path, to: u32) -> Modes {
    let modes = Modes(vec![(dir.to_owned(), mode(dir))]);
    chmod(dir, to);
    modes
}

fn not_run(why: &str) {
    let _ = writeln!(std::io::stderr(), "NOT-RUN: {why}");
}

/// Every setup database of the store.
fn databases(env: &Env) -> Vec<PathBuf> {
    let data = env.blindhunk_home.join("data");
    let roots = fs::read_dir(data.join("roots")).into_iter().flatten();
    roots
        .map(|e| e.unwrap().path())
        .chain([data.join("user")])
        .map(|dir| dir.join("setup.sqlite"))
        .filter(|db| db.exists())
        .collect()
}

fn query(env: &Env, sql: &str) -> Vec<Vec<Option<String>>> {
    let mut out = Vec::new();
    for db in databases(env) {
        let conn = Connection::open(db).unwrap();
        let mut statement = conn.prepare(sql).unwrap();
        let columns = statement.column_count();
        let rows = statement
            .query_map([], |row| {
                (0..columns).map(|i| row.get(i)).collect::<Result<_, _>>()
            })
            .unwrap();
        out.extend(rows.map(Result::unwrap));
    }
    out
}

/// The state of every transaction, oldest first.
fn states(env: &Env) -> Vec<String> {
    let rows = query(env, "SELECT state FROM transactions ORDER BY rowid");
    rows.into_iter().map(|r| r[0].clone().unwrap()).collect()
}

/// The bytes of `path` without the regions that the journal records for it, newest first: what
/// an uninstall would leave.
fn without_regions(env: &Env, format: Format, path: &Path) -> Vec<u8> {
    let mut bytes = read(path);
    for db in databases(env) {
        let conn = Connection::open(db).unwrap();
        let mut statement = conn
            .prepare("SELECT new_region FROM files WHERE path = ?1 ORDER BY rowid DESC")
            .unwrap();
        let regions = statement
            .query_map([path.to_str().unwrap()], |r| r.get::<_, Vec<u8>>(0))
            .unwrap();
        for region in regions.map(Result::unwrap) {
            bytes = block::remove(&bytes, format, &region).unwrap();
        }
    }
    bytes
}

/// Every temporary file of an install below `dir`.
fn temps(dir: &Path) -> Vec<PathBuf> {
    let names = manifest(dir).into_keys();
    names
        .filter(|p| p.to_string_lossy().contains(".bh-tmp-"))
        .collect()
}

/// A `doctor-mixed` repository with the user's own `settings.toml`, and its three targets.
fn mixed(env: &Env) -> (PathBuf, [PathBuf; 3]) {
    let repo = doctor_mixed(env);
    put(&repo.join(TOML), USER_TOML.as_bytes());
    chmod(&repo.join(TOML), 0o640);
    let targets = [AGENTS, TOML, JSON].map(|rel| repo.join(rel));
    (repo, targets)
}

fn configure(repo: &Path, body: &str) {
    fs::write(
        repo.join(".blindhunk.toml"),
        format!("schema_version = 1\n{body}"),
    )
    .unwrap();
}

#[test]
fn plan_lists_hosts_scope_actions_digests_capabilities() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let before = manifest(env.root.path());
    let listed = plan(run(&env, &repo, ALL));
    let printed = ok(run(&env, &repo, &["install", "--host", HOSTS]));
    assert_eq!(manifest(env.root.path()), before);
    assert_eq!(listed["scope"], "project");
    assert_eq!(listed["root"], repo.to_str().unwrap());
    assert_eq!(listed["applied"], false);
    assert_eq!(listed["host_trust_prompt"], "expected");
    let hosts: Vec<_> = listed["hosts"].as_array().unwrap().iter().collect();
    assert_eq!(hosts.len(), 3, "{listed}");
    for (host, id, capabilities) in [
        (hosts[0], "agents-md", json!(["skills"])),
        (hosts[1], "fixture-toml", json!(["hooks", "mcp"])),
        (hosts[2], "fixture-json", json!(["mcp", "skills"])),
    ] {
        assert_eq!(host["id"], id);
        assert_eq!(host["requested_capabilities"], capabilities);
    }
    assert_eq!(kinds(&listed), ["insert-block", "create", "separate-file"]);
    let agents = action(&listed, AGENTS);
    assert_eq!(agents["current_digest"], digest(&repo.join(AGENTS)));
    assert_eq!(action(&listed, TOML)["current_digest"], Value::Null);
    for rel in [AGENTS, TOML, JSON] {
        assert!(printed.contains(rel), "{printed}");
        assert!(
            printed.contains(text(action(&listed, rel), "intended_digest")),
            "{printed}"
        );
    }
    for (kind, rel, current) in [
        ("insert-block", AGENTS, digest(&repo.join(AGENTS))),
        ("create", TOML, "absent".into()),
    ] {
        let entry = format!(
            "  {kind} {}\n    current: {}\n    intended: {}\n",
            repo.join(rel).display(),
            current,
            text(action(&listed, rel), "intended_digest"),
        );
        assert!(printed.contains(&entry), "{entry}{printed}");
    }
    for part in [
        "scope: project\n",
        "hosts: agents-md, fixture-toml, fixture-json\n",
        "fixture-toml v1: hooks, mcp\n",
        "host_trust_prompt: expected\n",
    ] {
        assert!(printed.contains(part), "{printed}");
    }
    assert!(
        printed.ends_with(&format!(
            "NOT APPLIED, rerun with --yes: blindhunk install --host {HOSTS} --yes\n"
        )),
        "{printed}"
    );

    // What the plan announced is what `--yes` writes.
    let applied = plan(run(&env, &repo, APPLY));
    assert_eq!(applied["applied"], true);
    // With nothing left to write, a preview asks for no `--yes`.
    let again = ok(run(&env, &repo, &["install", "--host", HOSTS]));
    assert!(again.ends_with("\nnothing to change\n"), "{again}");
    assert!(!again.contains("NOT APPLIED"), "{again}");
    assert!(text(&applied, "txn_id").starts_with("BH-TXN-"));
    for rel in [AGENTS, TOML, JSON] {
        let intended = &action(&listed, rel)["intended_digest"];
        assert_eq!(*intended, digest(&repo.join(rel)), "{rel}");
    }
    assert_eq!(states(&env), ["committed"]);
    assert_eq!(temps(&repo), Vec::<PathBuf>::new());
    assert_eq!(
        query(&env, "SELECT kind FROM transactions"),
        [[Some("install".to_owned())]]
    );
    let row = query(
        &env,
        "SELECT CAST(adapter_version AS TEXT), CAST(mode AS TEXT), pre_digest FROM files \
         WHERE adapter = 'agents-md'",
    );
    let before = action(&listed, AGENTS)["current_digest"].as_str().unwrap();
    let mode = mode(&repo.join(AGENTS)).to_string();
    let expected = [Some("1".to_owned()), Some(mode), Some(before.to_owned())];
    assert_eq!(row, [expected]);
}

#[test]
fn repo_integration_keys_only_narrow_capabilities() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let capabilities = |plan: &Value| plan["hosts"][1]["requested_capabilities"].clone();

    configure(&repo, "[integration]\nhooks = false\n");
    let unapproved = plan(run(&env, &repo, ALL));
    assert_eq!(capabilities(&unapproved), json!(["hooks", "mcp"]));
    assert_eq!(unapproved["repo_config"], "untrusted (not applied)");
    let printed = ok(run(&env, &repo, &["install"]));
    assert!(printed.contains("blindhunk config approve"), "{printed}");

    ok(run(&env, &repo, &["config", "approve"]));
    let narrowed = plan(run(&env, &repo, ALL));
    assert_eq!(narrowed["repo_config"], "applied");
    assert_eq!(capabilities(&narrowed), json!(["mcp"]));

    // The repository asks for MCP, the user's own file says no.
    configure(&repo, "[integration]\nmcp = \"auto\"\n");
    ok(run(&env, &repo, &["config", "approve"]));
    put(
        &env.blindhunk_home.join("config/config.toml"),
        b"schema_version = 1\n[integration]\nmcp = \"off\"\n",
    );
    let narrowed = plan(run(&env, &repo, ALL));
    assert_eq!(capabilities(&narrowed), json!(["hooks"]));
    // The user scope reads the same approvals.
    fs::remove_file(env.blindhunk_home.join("config/config.toml")).unwrap();
    configure(&repo, "[integration]\nhooks = false\n");
    ok(run(&env, &repo, &["config", "approve"]));
    let user = plan(run(
        &env,
        &repo,
        &[
            "install",
            "--host",
            "fixture-toml",
            "--scope",
            "user",
            "--json",
        ],
    ));
    assert_eq!(user["hosts"][0]["requested_capabilities"], json!(["mcp"]));

    // No block is written for a host with every capability switched off (DEC-059 (1)).
    configure(&repo, "[integration]\nskills = false\n");
    ok(run(&env, &repo, &["config", "approve"]));
    let args = ["install", "--host", "agents-md"];
    let printed = ok(run(&env, &repo, &args));
    assert!(printed.contains("agents-md v1: none\n"), "{printed}");
    let applied = plan(run(
        &env,
        &repo,
        &["install", "--host", "agents-md", "--yes", "--json"],
    ));
    assert_eq!(applied["hosts"][0]["requested_capabilities"], json!([]));
    assert_eq!(applied["hosts"][0]["version"], 1);
    assert_eq!(applied["default_hosts"], false);
    let agents = String::from_utf8(read(&repo.join(AGENTS))).unwrap();
    let note = text(action(&applied, AGENTS), "note");
    assert!(
        !agents.contains(">>> blindhunk:") && note.contains("`integration.skills`"),
        "{note}\n{agents}"
    );
}

/// DEC-059 (1) over a host with several keys, a separate file and a trust prompt.
#[test]
fn switched_off_hosts_expect_no_trust_prompt_and_write_nothing() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configure(
        &repo,
        "[integration]\nhooks = false\nmcp = \"off\"\nskills = false\n",
    );
    ok(run(&env, &repo, &["config", "approve"]));
    let before = manifest(&repo);
    let applied = plan(run(&env, &repo, APPLY));
    assert_eq!(kinds(&applied), ["none", "none", "none"], "{applied}");
    assert_eq!(applied["host_trust_prompt"], "none", "{applied}");
    let note = text(action(&applied, TOML), "note");
    assert!(
        note.contains("`integration.hooks` is `false`")
            && note.contains("`integration.mcp` is `off`"),
        "{note}"
    );
    assert_eq!(manifest(&repo), before);
}

#[test]
fn a_policy_ceiling_bounds_the_install() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let policy = env.root.path().join("policy.toml");
    fs::write(
        &policy,
        "schema_version = 1\n[repair]\nmax_iterations = 3\n",
    )
    .unwrap();
    configure(&repo, "[repair]\nmax_iterations = 5\n");
    ok(run(&env, &repo, &["config", "approve"]));
    let before = manifest(&repo);
    let flag = format!("--policy={}", policy.display());
    let args = ["install", "--yes", "--json", &flag];
    refused(&env, &repo, &args, "config_relaxation_refused");
    assert_eq!(manifest(&repo), before);
    assert_eq!(states(&env), Vec::<String>::new());
}

#[test]
fn an_edited_separate_file_is_user_modified() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let args = ["install", "--host", "fixture-json", "--yes", "--json"];
    let applied = plan(run(&env, &repo, &args));
    assert_eq!(applied["default_hosts"], false);
    let file = repo.join(JSON);
    fs::write(&file, "{}\n").unwrap();
    let out = run(&env, &repo, &args);
    let kept = error(&out, 3, "user_modified");
    assert_eq!(kept["details"]["files"], json!([file]));
    assert_eq!(read(&file), b"{}\n");
    let listed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let kept = action(&listed, JSON);
    assert_eq!(kept["user_modified"], true);
    assert_eq!(kept["intended_digest"], kept["current_digest"]);
    let printed = run(&env, &repo, &["install", "--host", "fixture-json", "--yes"]);
    let printed = String::from_utf8(printed.stdout).unwrap();
    for part in [
        "repo config: absent\n",
        "note: user_modified, kept: ",
        "nothing to change\n",
    ] {
        assert!(printed.contains(part), "{printed}");
    }

    // What an aborted transaction would have written is not written.
    fs::remove_file(&file).unwrap();
    error(&touched(&env, &repo, 1, &args), 3, "concurrent_edit");
    fs::write(&file, "{}\n").unwrap();
    let db = Connection::open(databases(&env).remove(0)).unwrap();
    let sql = "UPDATE files SET post_digest = ?1 \
               WHERE txn IN (SELECT id FROM transactions WHERE state = 'aborted')";
    assert_eq!(db.execute(sql, [digest(&file)]).unwrap(), 1);
    drop(db);
    error(&run(&env, &repo, &args), 3, "user_modified");
}

/// The lock of an installer of the project scope, held by this process.
fn holding_the_lock(env: &Env) -> InstallLock {
    let db = databases(env).remove(0);
    let id = db.parent().unwrap().file_name().unwrap().to_str().unwrap();
    let store = Store::open(&Location {
        data: env.blindhunk_home.join("data"),
        cache: env.blindhunk_home.join("cache"),
    })
    .unwrap();
    store.lock(SetupScope::Project(id)).unwrap()
}

#[test]
fn a_lock_is_held_through_the_apply_and_before_the_journal_is_read() {
    // Two repositories share the journal and the lock of the user scope.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = env.root.path().canonicalize().unwrap().join("second");
    copy_fixture("repos/doctor-mixed", &other);
    git(&env, &other, &["init", "-q", "-b", "main"]);
    let pause = env.root.path().join("pause");
    fs::create_dir(&pause).unwrap();
    let user = ["install", "--scope", "user", "--yes", "--json"];
    let mut first = command(&env, &repo, &user);
    first
        .env("BLINDHUNK_TEST_INSTALL_PAUSE_DIR", &pause)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut first = first.spawn().unwrap();
    wait_for(&pause.join("paused"), &mut first);
    refused(&env, &other, &user, "store_busy");
    fs::write(pause.join("resume"), "").unwrap();
    assert_eq!(plan(first.wait_with_output().unwrap())["applied"], true);

    // A pending transaction is only looked at under the lock.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    killed(&env, &repo, APPLY);
    let lock = holding_the_lock(&env);
    refused(&env, &repo, APPLY, "store_busy");
    drop(lock);
    refused(&env, &repo, APPLY, "recovery_pending");
}

#[test]
fn a_failure_after_a_rename_or_of_a_removal_is_recovered_or_left_pending() {
    for n in 1..=3 {
        let env = Env::new();
        let (repo, targets) = mixed(&env);
        let before = manifest(&repo);
        let mut cmd = command(&env, &repo, APPLY);
        cmd.env("BLINDHUNK_TEST_INSTALL_FAIL_AFTER_RENAME", n.to_string());
        let failed = error(&cmd.output().unwrap(), 3, "io_error");
        assert_eq!(manifest(&repo), before, "{n}: {failed}");
        assert_eq!(states(&env), ["aborted"], "{n}");
        assert_eq!(temps(&repo), Vec::<PathBuf>::new());
        assert!(!targets[2].exists());
    }

    // The temporary file of a write that did not happen cannot be removed: it stays on record.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let mut cmd = command(&env, &repo, APPLY);
    cmd.env("BLINDHUNK_TEST_INSTALL_TOUCH_BEFORE_RENAME", "1")
        .env("BLINDHUNK_TEST_INSTALL_FAIL_UNLINK", "1");
    let failed = error(&cmd.output().unwrap(), 3, "concurrent_edit");
    assert!(
        text(&failed, "message").contains("stays pending"),
        "{failed}"
    );
    assert_eq!(states(&env), ["pending"]);
    let left = temps(&repo);
    assert_eq!(left.len(), 1, "{left:?}");
    let journaled = query(&env, "SELECT temp FROM files");
    assert!(journaled.contains(&vec![Some(left[0].display().to_string())]));
}

#[test]
fn a_created_directory_is_journaled_before_it_is_made() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    killed(&env, &repo, APPLY);
    let rows = query(
        &env,
        "SELECT path, CAST(mode AS TEXT), CAST(created AS TEXT) FROM files WHERE block = '/'",
    );
    let dir = repo.join(".fixturehost").display().to_string();
    let expected = [Some(dir), Some(0o755.to_string()), Some("1".to_owned())];
    assert_eq!(rows, [expected]);
}

#[test]
fn a_revert_removes_only_what_the_transaction_made() {
    let apply = |env: &Env, repo: &Path, hosts: &str| {
        let args = ["install", "--host", hosts, "--yes", "--json"];
        error(&touched(env, repo, 2, &args), 3, "concurrent_edit");
        assert_eq!(states(env), ["aborted"], "{hosts}");
    };
    // An empty file of the user stays, empty.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    fs::write(repo.join(AGENTS), "").unwrap();
    apply(&env, &repo, "agents-md,fixture-json");
    assert_eq!(read(&repo.join(AGENTS)), b"");

    // A file of BlindHunk's own goes by its digest.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    apply(&env, &repo, "fixture-json,agents-md");
    assert!(!repo.join(".fixturehost").exists());

    // A directory that someone else put a file into stays.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    apply(&env, &repo, "fixture-toml,fixture-json");
    assert!(!repo.join(TOML).exists());
    assert_eq!(read(&repo.join(JSON)), b"\n");
}

#[test]
fn a_store_path_that_would_hide_a_journal_is_store_error() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let user = ["install", "--scope", "user", "--yes", "--json"];
    ok(run(&env, &repo, &user));
    let data = env.blindhunk_home.join("data");
    let dir = data.join("user");
    let db = dir.join("setup.sqlite");
    let aside = env.root.path().join("aside");
    let refuse = |why: &str| {
        let error = refused(&env, &repo, &user, "store_error");
        assert!(text(&error, "message").contains(why), "{error}");
    };
    // A linked directory, a linked database, a file where the directory belongs.
    for path in [&dir, &db] {
        fs::rename(path, &aside).unwrap();
        symlink(&aside, path).unwrap();
        refuse("is a symlink");
        fs::remove_file(path).unwrap();
        fs::rename(&aside, path).unwrap();
    }
    fs::rename(&dir, &aside).unwrap();
    fs::write(&dir, "").unwrap();
    refuse("is not a directory");
    fs::remove_file(&dir).unwrap();
    fs::rename(&aside, &dir).unwrap();
    // A directory that cannot be searched.
    chmod(&dir, 0o000);
    if dir.join("setup.sqlite").symlink_metadata().is_ok() {
        not_run("a directory of mode 0000 is searchable (root?)");
    } else {
        refuse("cannot be examined");
    }
    chmod(&dir, 0o700);
    // A data directory that is a link is not this user's store.
    fs::rename(&data, &aside).unwrap();
    symlink(&aside, &data).unwrap();
    refuse("no approval in it would be read");
}

#[test]
fn the_output_says_what_was_done() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let link = env.root.path().join("linked-home");
    symlink(&env.home, &link).unwrap();
    let args = ["install", "--scope", "user", "--no-color"];
    let printed = ok(run(&env, &repo, &args));
    assert!(
        printed.ends_with("blindhunk install --scope user --no-color --yes\n"),
        "{printed}"
    );
    // A linked HOME is followed to where it leads.
    let mut cmd = command(&env, &repo, &["install", "--scope", "user", "--yes"]);
    let printed = ok(cmd.env("HOME", &link).output().unwrap());
    assert!(
        printed.contains("APPLIED as transaction BH-TXN-"),
        "{printed}"
    );
    assert!(
        printed.contains(&format!("root: {}\n", env.home.display())),
        "{printed}"
    );

    let listed = plan(run(&env, &repo, &["install", "--json"]));
    assert_eq!(listed["default_hosts"], true);
    let empty = refused(
        &env,
        &repo,
        &["install", "--host", "", "--json"],
        "invalid_argument",
    );
    assert!(
        text(&empty, "message").contains("`--host` holds an empty id"),
        "{empty}"
    );

    // The result of `--json` comes after the apply: a failure to write it says what was done.
    let Ok(full) = fs::OpenOptions::new().write(true).open("/dev/full") else {
        not_run("no /dev/full");
        return;
    };
    let mut cmd = command(&env, &repo, APPLY);
    let out = cmd.stdout(full).stderr(Stdio::piped()).output().unwrap();
    let failed = error(&out, 3, "io_error");
    assert!(
        text(&failed, "message").contains("is applied, but"),
        "{failed}"
    );
    assert_eq!(states(&env), ["committed"; 2]);
}

/// An approved repository file and a user install, so that both setup databases are there.
fn approved_twice() -> (Env, PathBuf, PathBuf, PathBuf) {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configure(&repo, "[integration]\nhooks = false\n");
    ok(run(&env, &repo, &["config", "approve"]));
    ok(run(
        &env,
        &repo,
        &[
            "install",
            "--host",
            "fixture-toml",
            "--scope",
            "user",
            "--yes",
        ],
    ));
    let (user, root) = databases(&env)
        .into_iter()
        .partition::<Vec<_>, _>(|db| db.components().any(|part| part.as_os_str() == "user"));
    (env, repo, root[0].clone(), user[0].clone())
}

/// Runs `args` while the log of `db` is there without its index, as between the two steps of
/// another command's open. The log goes once the command is about to look again, after
/// `meanwhile`.
fn looked_again(
    env: &Env,
    repo: &Path,
    args: &[&str],
    db: &Path,
    meanwhile: impl FnOnce(),
) -> Output {
    let log = db.with_file_name("setup.sqlite-wal");
    fs::write(&log, "").unwrap();
    let seen = env.root.path().join("second-look");
    let mut cmd = command(env, repo, args);
    cmd.env("BLINDHUNK_TEST_INSTALL_SECOND_LOOK", &seen)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    wait_for(&seen, &mut child);
    meanwhile();
    fs::remove_file(&log).unwrap();
    // The command waits while this file is there.
    fs::remove_file(&seen).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn a_store_that_another_command_is_changing_is_looked_at_again() {
    let (env, repo, root, user) = approved_twice();
    let preview: &[&str] = &[
        "install",
        "--host",
        "fixture-toml",
        "--scope",
        "user",
        "--json",
    ];
    let applied: &[&str] = &[
        "install",
        "--host",
        "fixture-toml",
        "--scope",
        "user",
        "--yes",
        "--json",
    ];
    // The approvals of a preview and of `--yes`, then the journal of a preview.
    for (db, args) in [(&root, ALL), (&root, applied), (&user, preview)] {
        let out = plan(looked_again(&env, &repo, args, db, || ()));
        assert_eq!(out["repo_config"], "applied", "{out}");
    }
}

#[test]
fn the_time_a_look_is_held_is_not_part_of_the_limit() {
    let (env, repo, root, _) = approved_twice();
    // The log stays: the fault lasts, and only the limit ends the looks.
    fs::write(root.with_file_name("setup.sqlite-wal"), "").unwrap();
    let seen = env.root.path().join("second-look");
    let mut cmd = command(&env, &repo, ALL);
    cmd.env("BLINDHUNK_TEST_INSTALL_SECOND_LOOK", &seen)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    wait_for(&seen, &mut child);
    // Longer than the limit, which is a second.
    std::thread::sleep(Duration::from_millis(1500));
    let released = Instant::now();
    fs::remove_file(&seen).unwrap();
    let out = child.wait_with_output().unwrap();
    error(&out, 3, "store_error");
    // The rest of the second is still to run.
    let rest = released.elapsed();
    assert!(rest > Duration::from_millis(300), "{rest:?}");
}

#[test]
fn a_preview_reads_the_journal_after_it_has_waited_for_the_approvals() {
    let (env, repo, root, _) = approved_twice();
    let preview: &[&str] = &[
        "install",
        "--host",
        "fixture-toml",
        "--scope",
        "user",
        "--json",
    ];
    let out = looked_again(&env, &repo, preview, &root, || {
        // Another install records its intent while the preview waits.
        let store = Store::open(&Location {
            data: env.blindhunk_home.join("data"),
            cache: env.blindhunk_home.join("cache"),
        })
        .unwrap();
        let journal = store.setup(SetupScope::User).unwrap();
        journal.begin(TxnKind::Install, None, &[]).unwrap();
        // Longer than the limit of the looks: the time the command is held does not count.
        std::thread::sleep(Duration::from_millis(1500));
    });
    error(&out, 3, "recovery_pending");
}

#[test]
fn an_approval_that_cannot_be_read_refuses_install() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configure(&repo, "[integration]\nhooks = false\n");
    ok(run(&env, &repo, &["config", "approve"]));
    let db = databases(&env).remove(0);
    let before = manifest(&repo);

    let holder = Connection::open(&db).unwrap();
    holder
        .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT")
        .unwrap();
    // An exclusive connection keeps its index in memory; with the file beside the log, a reader
    // opens the database and finds it locked.
    let index = db.with_file_name("setup.sqlite-shm");
    assert!(!index.exists());
    fs::write(&index, "").unwrap();
    // The mode of the database: an index with another one is not read as SQLite's own.
    chmod(&index, 0o600);
    // The user scope has its own journal and reads the root's approvals all the same.
    let user: &[&str] = &[
        "install",
        "--host",
        "fixture-toml",
        "--scope",
        "user",
        "--json",
    ];
    for args in [ALL, APPLY, user] {
        refused(&env, &repo, args, "store_busy");
    }
    drop(holder);

    // A link where the store directory of the root belongs would hide the approval.
    let dir = db.parent().unwrap();
    let aside = env.root.path().join("aside");
    fs::rename(dir, &aside).unwrap();
    symlink(&aside, dir).unwrap();
    for args in [ALL, APPLY] {
        refused(&env, &repo, args, "store_error");
    }
    fs::remove_file(dir).unwrap();
    fs::rename(&aside, dir).unwrap();

    for name in ["setup.sqlite-wal", "setup.sqlite-shm"] {
        let _ = fs::remove_file(dir.join(name));
    }
    fs::write(&db, b"not a database, but long enough to be read as one").unwrap();
    for args in [ALL, APPLY] {
        refused(&env, &repo, args, "store_error");
    }
    assert_eq!(manifest(&repo), before);
}

#[test]
fn unsupported_host_refuses_whole_plan() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let before = manifest(env.root.path());
    let args = ["install", "--host", "agents-md,codex", "--yes", "--json"];
    let error = refused(&env, &repo, &args, "adapter_unsupported");
    assert_eq!(
        error["details"]["unsupported"],
        json!([{"id": "codex", "owner": "blindhunk-hosts-codex"}])
    );
    let out = run(&env, &repo, &["install", "--host", "codex,pi,agents-md"]);
    let printed = String::from_utf8(out.stderr).unwrap();
    for part in ["codex blindhunk-hosts-codex", "pi blindhunk-hosts-pi"] {
        assert!(printed.contains(part), "{printed}");
    }
    assert_eq!(manifest(env.root.path()), before);
}

#[test]
fn unknown_host_is_invalid_argument_listing_known_ids() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let before = manifest(env.root.path());
    for list in ["nosuch", "agents-md,nosuch", "codex,nosuch", "a\u{1b}[2J"] {
        let args = ["install", "--host", list, "--yes", "--json"];
        let error = refused(&env, &repo, &args, "invalid_argument");
        let known = error["details"]["known_ids"].as_array().unwrap();
        for id in ["agents-md", "codex", "fixture-toml"] {
            assert!(known.contains(&json!(id)), "{error}");
        }
        assert!(!text(&error, "message").contains('\u{1b}'), "{error}");
    }
    for list in ["", "agents-md,,fixture-toml", "agents-md,"] {
        let args = ["install", "--host", list, "--yes", "--json"];
        refused(&env, &repo, &args, "invalid_argument");
    }
    assert_eq!(manifest(env.root.path()), before);

    let twice = [
        "install",
        "--host",
        "agents-md,agents-md",
        "--host",
        "agents-md",
    ];
    let printed = ok(run(&env, &repo, &twice));
    assert!(printed.contains("hosts: agents-md\n"), "{printed}");
    assert!(
        printed.ends_with("blindhunk install --host agents-md --yes\n"),
        "{printed}"
    );
}

#[test]
fn scopes_write_only_their_root() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let home = manifest(&env.home);
    let printed = ok(run(&env, &repo, &["install"]));
    let header = format!(
        "scope: project\nroot: {}\nhosts (default): {}\n",
        repo.display(),
        HOSTS.replace(',', ", ")
    );
    assert!(printed.starts_with(&header), "{printed}");
    ok(run(&env, &repo, &["install", "--yes"]));
    assert_eq!(manifest(&env.home), home);
    assert_eq!(mode(&repo.join(".fixturehost")), 0o755);
    assert_eq!(mode(&repo.join(TOML)), 0o644);

    let args = [
        "install",
        "--host",
        "agents-md",
        "--scope",
        "user",
        "--yes",
        "--json",
    ];
    let refusal = refused(&env, &repo, &args, "invalid_argument");
    assert!(
        text(&refusal, "message").contains("agents-md supports only --scope project"),
        "{refusal}"
    );

    let policy = env.root.path().join("my policy's.toml");
    fs::write(&policy, "schema_version = 1\n").unwrap();
    let user = [
        "install",
        "--scope",
        "user",
        "--policy",
        policy.to_str().unwrap(),
    ];
    let printed = ok(run(&env, &repo, &user));
    assert!(
        printed.contains("hosts (default): fixture-toml, fixture-json\n"),
        "{printed}"
    );
    let quoted = policy.to_str().unwrap().replace('\'', "'\\''");
    let rerun = format!("blindhunk install --scope user --policy='{quoted}' --yes\n");
    assert!(printed.ends_with(&rerun), "{printed}");
    // A file name that starts like a flag stays the value of `--policy`.
    fs::write(repo.join("-p.toml"), "schema_version = 1\n").unwrap();
    // The project is installed, so only the user scope still has a rerun line.
    let flagged = ["install", "--scope", "user", "--policy=-p.toml"];
    let printed = ok(run(&env, &repo, &flagged));
    assert!(
        printed.ends_with("blindhunk install --scope user --policy=-p.toml --yes\n"),
        "{printed}"
    );
    ok(run(&env, &repo, &["install", "--policy=-p.toml", "--yes"]));
    fs::remove_file(repo.join("-p.toml")).unwrap();
    let project = manifest(&repo);
    ok(run(&env, &repo, &["install", "--scope", "user", "--yes"]));
    assert_eq!(manifest(&repo), project);
    assert_eq!(mode(&env.home.join(".fixturehost")), 0o700);
    assert_eq!(mode(&env.home.join(TOML)), 0o600);
    assert_eq!(mode(&env.home.join(JSON)), 0o600);
    assert!(!env.home.join(AGENTS).exists());

    let mut cmd = command(&env, &repo, &["install", "--scope", "user", "--json"]);
    let out = cmd.env_remove("HOME").output().unwrap();
    let failed = error(&out, 3, "invalid_argument");
    assert!(text(&failed, "message").contains("HOME"), "{failed}");
}

#[test]
fn repo_scope_key_is_config_invalid() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configure(&repo, "[integration]\nscope = \"user\"\n");
    let (project, home) = (manifest(&repo), manifest(&env.home));
    for args in [ALL, APPLY] {
        let error = refused(&env, &repo, args, "config_invalid");
        assert!(
            text(&error, "message").contains("integration.scope"),
            "{error}"
        );
    }
    assert_eq!(manifest(&repo), project);
    assert_eq!(manifest(&env.home), home);
}

/// A supplementary group of this process that is not its own.
fn other_group() -> Option<u32> {
    let mut groups = [0; 64];
    // SAFETY: `getgroups` writes at most the length it is given into the live array.
    let n = unsafe { libc::getgroups(64, groups.as_mut_ptr()) };
    // SAFETY: `getegid` cannot fail.
    let own = unsafe { libc::getegid() };
    let n = usize::try_from(n).ok()?;
    groups[..n].iter().copied().find(|&g| g != own)
}

fn crlf_only(bytes: &[u8]) -> bool {
    let lines = bytes.iter().enumerate().filter(|&(_, &b)| b == b'\n');
    lines
        .into_iter()
        .all(|(at, _)| at > 0 && bytes[at - 1] == b'\r')
}

fn position(bytes: &[u8], needle: &str) -> usize {
    bytes
        .windows(needle.len())
        .position(|w| w == needle.as_bytes())
        .unwrap_or_else(|| panic!("{needle}"))
}

#[test]
fn install_on_customized_preserves_outside_bytes() {
    let env = Env::new();
    copy_fixture("homes/customized", &env.home);
    let mixed = doctor_mixed(&env);
    let repo = mixed.with_file_name("dépôt ✓ mixte");
    fs::rename(&mixed, &repo).unwrap();
    let settings = env.home.join(TOML);
    match other_group().map(|gid| std::os::unix::fs::chown(&settings, None, Some(gid))) {
        Some(Ok(())) => {}
        // `EINVAL`: the group has no mapping in this user namespace.
        Some(Err(e)) if e.raw_os_error() == Some(libc::EINVAL) => {
            not_run("the supplementary group is not mapped here");
        }
        Some(Err(e)) => panic!("chown: {e}"),
        None => not_run("no supplementary group: the group of a target stays the default"),
    }
    let gid = fs::metadata(&settings).unwrap().gid();
    let (original, agents) = (read(&settings), read(&repo.join(AGENTS)));
    let home = manifest(&env.home);

    ok(run(
        &env,
        &repo,
        &["install", "--host", "agents-md", "--yes"],
    ));
    let user = [
        "install",
        "--host",
        "fixture-toml,fixture-json",
        "--scope",
        "user",
        "--yes",
    ];
    ok(run(&env, &repo, &user));

    let block = read(&repo.join(AGENTS));
    assert_eq!(outside_regions(&block), agents);
    assert!(
        block.starts_with(&[&agents[..], b"\n\n<!-- >>> blindhunk:agents-md:main v1"].concat())
    );
    assert!(block.ends_with(b"<!-- <<< blindhunk:agents-md:main <<< -->\n"));
    assert_eq!(
        without_regions(&env, Format::Markdown, &repo.join(AGENTS)),
        agents
    );

    let edited = read(&settings);
    assert!(crlf_only(&edited));
    assert!(position(&edited, "blindhunk_version") < position(&edited, "[editor]"));
    assert!(edited.ends_with(b"# <<< blindhunk:fixture-toml:hooks <<<\r\n"));
    assert_eq!(outside_regions(&edited), original);
    assert_eq!(without_regions(&env, Format::Toml, &settings), original);
    let meta = fs::metadata(&settings).unwrap();
    assert_eq!((meta.mode() & 0o7777, meta.gid()), (0o640, gid));

    let mut after = manifest(&env.home);
    assert!(after.remove(Path::new(JSON)).is_some());
    let kept: Vec<_> = home.iter().filter(|&(p, _)| p != Path::new(TOML)).collect();
    let now: Vec<_> = after
        .iter()
        .filter(|&(p, _)| p != Path::new(TOML))
        .collect();
    assert_eq!(now, kept);

    // A file with a final line end and no table.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let settings = env.home.join(TOML);
    put(&settings, b"a = 1\n");
    ok(run(
        &env,
        &repo,
        &[
            "install",
            "--host",
            "fixture-toml",
            "--scope",
            "user",
            "--yes",
        ],
    ));
    assert_eq!(outside_regions(&read(&settings)), b"a = 1");
    assert_eq!(without_regions(&env, Format::Toml, &settings), b"a = 1\n");
}

#[test]
fn existing_top_level_key_is_config_invalid() {
    let env = Env::new();
    let (repo, _) = mixed(&env);
    put(
        &repo.join(TOML),
        b"blindhunk_version = 9\n[editor]\nx = 1\n",
    );
    let before = manifest(&repo);
    for args in [ALL, APPLY] {
        let error = refused(&env, &repo, args, "config_invalid");
        let message = text(&error, "message");
        assert!(
            message.contains("blindhunk_version") && message.contains(TOML),
            "{error}"
        );
    }
    assert_eq!(manifest(&repo), before);

    // A marker that cannot be read is not the user's edit of a block: nothing is written.
    fs::remove_file(repo.join(TOML)).unwrap();
    let marker = format!(
        "a\n<!-- >>> blindhunk:agents-md:main v1 blake3={} >>> -->\nb\n",
        "0".repeat(64)
    );
    put(&repo.join(AGENTS), marker.as_bytes());
    let before = manifest(&repo);
    for args in [ALL, APPLY] {
        let error = refused(&env, &repo, args, "config_invalid");
        assert!(text(&error, "message").contains("AGENTS.md"), "{error}");
    }
    assert_eq!(manifest(&repo), before);
    assert_eq!(states(&env), Vec::<String>::new());
}

#[test]
fn second_install_has_zero_actions() {
    let env = Env::new();
    let (repo, targets) = mixed(&env);
    ok(run(&env, &repo, APPLY));
    let times = |targets: &[PathBuf]| -> Vec<_> {
        let meta = targets.iter().map(|p| fs::metadata(p).unwrap());
        meta.map(|m| (m.mtime(), m.mtime_nsec(), m.ino())).collect()
    };
    let before = (manifest(&repo), times(&targets));
    for args in [ALL, APPLY] {
        let second = plan(run(&env, &repo, args));
        assert_eq!(kinds(&second), ["none"; 3], "{second}");
        assert_eq!(second["applied"], false);
    }
    assert_eq!((manifest(&repo), times(&targets)), before);
    assert_eq!(states(&env), ["committed"]);

    // Blocks of an older version are left to `install update`.
    for args in [ALL, APPLY] {
        let mut cmd = command(&env, &repo, args);
        let newer = plan(
            cmd.env("BLINDHUNK_TEST_ADAPTER_VERSION", "2")
                .output()
                .unwrap(),
        );
        assert_eq!(kinds(&newer), ["none"; 3], "{newer}");
        for rel in [AGENTS, TOML, JSON] {
            let note = text(action(&newer, rel), "note");
            assert!(note.contains("blindhunk install update"), "{newer}");
        }
    }
    assert_eq!((manifest(&repo), times(&targets)), before);

    // A missing block is not put beside one of another version.
    let whole = String::from_utf8(read(&targets[1])).unwrap();
    let cut = whole.find("\n# >>> blindhunk:fixture-toml:hooks").unwrap();
    fs::write(&targets[1], &whole[..cut]).unwrap();
    let mut cmd = command(&env, &repo, APPLY);
    let newer = plan(
        cmd.env("BLINDHUNK_TEST_ADAPTER_VERSION", "2")
            .output()
            .unwrap(),
    );
    assert_eq!(kinds(&newer), ["none"; 3], "{newer}");
    assert_eq!(read(&targets[1]), &whole.as_bytes()[..cut]);
    // The same version puts it back.
    let restored = plan(run(&env, &repo, APPLY));
    assert_eq!(
        kinds(&restored),
        ["none", "insert-block", "none"],
        "{restored}"
    );
    assert_eq!(read(&targets[1]), whole.as_bytes());
    fs::remove_dir_all(&env.blindhunk_home).unwrap();
    let before = (manifest(&repo), times(&targets));

    // As cloned by a colleague: the blocks are there, this machine has no journal row.
    let cloned = plan(run(&env, &repo, APPLY));
    assert_eq!(kinds(&cloned), ["none"; 3], "{cloned}");
    // The note of the two files with blocks; the separate file holds none.
    for (action, block) in [(0, "agents-md:main"), (1, "fixture-toml:core")] {
        let note = text(&cloned["actions"][action], "note");
        let told = format!("block `{block}` was installed elsewhere");
        assert!(note.contains(&told), "{cloned}");
        assert!(
            note.contains("`uninstall` here does not remove it"),
            "{note}"
        );
    }
    assert_eq!(manifest(&repo), before.0);
    assert_eq!(states(&env), Vec::<String>::new());
}

fn touched(env: &Env, cwd: &Path, n: usize, args: &[&str]) -> Output {
    let mut cmd = command(env, cwd, args);
    cmd.env("BLINDHUNK_TEST_INSTALL_TOUCH_BEFORE_RENAME", n.to_string());
    cmd.output().unwrap()
}

#[test]
fn concurrent_edit_aborts_and_restores() {
    for n in 1..=3 {
        let env = Env::new();
        let (repo, targets) = mixed(&env);
        let before: Vec<Option<Vec<u8>>> = targets.iter().map(|p| fs::read(p).ok()).collect();
        let out = touched(&env, &repo, n, APPLY);
        let error = error(&out, 3, "concurrent_edit");
        assert!(
            text(&error, "remedy").contains(&format!("`blindhunk install --host {HOSTS}`")),
            "{error}"
        );
        for (i, (target, before)) in targets.iter().zip(&before).enumerate() {
            let mut expected = before.clone();
            if i + 1 == n {
                expected.get_or_insert_default().push(b'\n');
            }
            assert_eq!(fs::read(target).ok(), expected, "{n}: {target:?}");
        }
        assert_eq!(mode(&targets[1]), 0o640);
        assert_eq!(states(&env), ["aborted"], "{n}");
        assert_eq!(temps(&repo), Vec::<PathBuf>::new());
    }

    // A file and a directory that the transaction would have created are removed.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let before = manifest(&repo);
    let args = [
        "install",
        "--host",
        "fixture-toml,agents-md",
        "--yes",
        "--json",
    ];
    error(&touched(&env, &repo, 2, &args), 3, "concurrent_edit");
    let mut after = manifest(&repo);
    after.remove(Path::new(AGENTS));
    let mut before = before;
    before.remove(Path::new(AGENTS));
    assert_eq!(after, before);

    // An error at the last file, after the earlier one was renamed.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let host = repo.join(".fixturehost");
    fs::create_dir(&host).unwrap();
    chmod(&host, 0o555);
    if fs::write(host.join("probe"), "").is_ok() {
        not_run("a directory of mode 0555 is writable (root?)");
        return;
    }
    chmod(&host, 0o755);
    let before = manifest(&repo);
    let args = [
        "install",
        "--host",
        "agents-md,fixture-json",
        "--yes",
        "--json",
    ];
    // The plan refuses such a directory, so it is shut only once the plan is made.
    let pause = env.root.path().join("pause");
    fs::create_dir(&pause).unwrap();
    let mut cmd = command(&env, &repo, &args);
    cmd.env("BLINDHUNK_TEST_INSTALL_PAUSE_DIR", &pause)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    wait_for(&pause.join("paused"), &mut child);
    chmod(&host, 0o555);
    fs::write(pause.join("resume"), "").unwrap();
    let out = child.wait_with_output().unwrap();
    chmod(&host, 0o755);
    let error = error(&out, 3, "io_error");
    assert!(
        text(&error, "remedy").contains("`blindhunk install --host agents-md,fixture-json`"),
        "{error}"
    );
    assert_eq!(manifest(&repo), before);
    assert_eq!(states(&env), ["aborted"]);
}

#[test]
fn a_directory_that_cannot_be_written_is_refused_by_the_preview_and_by_yes() {
    for (shut, host, rel) in [
        (".fixturehost", "fixture-json", ".fixturehost"),
        ("", "agents-md", ""),
    ] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let dir = repo.join(rel);
        fs::create_dir_all(repo.join(".fixturehost")).unwrap();
        let _modes = closed(&dir, 0o555);
        if fs::write(dir.join("probe"), "").is_ok() {
            not_run("a directory of mode 0555 is writable (root?)");
            return;
        }
        let before = manifest(&repo);
        for yes in [false, true] {
            let mut args = vec!["install", "--host", host, "--json"];
            args.extend(yes.then_some("--yes"));
            let out = run(&env, &repo, &args);
            let error = error(&out, 3, "io_error");
            let message = text(&error, "message");
            let named = format!("`{}` is not writable", repo.join(shut).display());
            let named = named.replace("/`", "`");
            assert!(message.contains(&named), "{message}");
        }
        assert_eq!(manifest(&repo), before);
        assert!(states(&env).is_empty());
    }
}

#[test]
fn only_the_last_directory_on_the_way_has_to_be_writable() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    fs::create_dir(repo.join(".fixturehost")).unwrap();
    let _modes = closed(&repo, 0o555);
    if fs::write(repo.join("probe"), "").is_ok() {
        not_run("a directory of mode 0555 is writable (root?)");
        return;
    }
    for yes in [false, true] {
        let mut args = vec!["install", "--host", "fixture-json", "--json"];
        args.extend(yes.then_some("--yes"));
        let out = run(&env, &repo, &args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
    }
    assert!(repo.join(".fixturehost/blindhunk.json").is_file());
}

#[test]
fn a_directory_that_cannot_be_read_is_refused_for_a_planned_write() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let dir = repo.join(".fixturehost");
    fs::create_dir(&dir).unwrap();
    let _modes = closed(&dir, 0o333);
    if fs::read_dir(&dir).is_ok() {
        not_run("a directory of mode 0333 is readable (root?)");
        return;
    }
    for yes in [false, true] {
        let mut args = vec!["install", "--host", "fixture-json", "--json"];
        args.extend(yes.then_some("--yes"));
        let error = error(&run(&env, &repo, &args), 3, "io_error");
        let named = format!("`{}` is not readable", dir.display());
        assert!(text(&error, "message").contains(&named), "{error}");
    }
    assert!(states(&env).is_empty());
}

#[test]
fn nothing_to_write_in_a_directory_that_cannot_be_written_is_no_refusal() {
    for (host, rel) in [("agents-md", ""), ("fixture-json", ".fixturehost")] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let preview = ["install", "--host", host, "--json"];
        let apply = ["install", "--host", host, "--yes"];
        ok(run(&env, &repo, &apply));
        // The fixture host has to trust the project before `doctor` calls it available.
        let trusted = json!({"trusted_projects": [repo]}).to_string();
        put(
            &env.home.join(".fixturehost/trust.json"),
            trusted.as_bytes(),
        );
        let dir = repo.join(rel);
        let _modes = closed(&dir, 0o555);
        if fs::write(dir.join("probe"), "").is_ok() {
            not_run("a directory of mode 0555 is writable (root?)");
            return;
        }
        assert_eq!(kinds(&plan(run(&env, &repo, &preview))), ["none"], "{host}");
        let printed = ok(run(&env, &repo, &apply));
        assert!(printed.contains("nothing to change\n"), "{printed}");
        let report = plan(run(&env, &repo, &["doctor", "--json"]));
        let domains = report["domains"].as_array().unwrap();
        let adapters = domains.iter().find(|d| d["name"] == "adapters").unwrap();
        let items = adapters["items"].as_array().unwrap();
        let own = items.iter().find(|i| i["id"] == host).unwrap();
        assert_eq!(own["status"], "available", "{own}");
    }
}

/// Waits for the file a paused `child` creates, under a watchdog.
fn wait_for(path: &Path, child: &mut std::process::Child) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !path.exists() {
        assert_eq!(child.try_wait().unwrap(), None, "the installer ended");
        assert!(Instant::now() < deadline, "the installer never paused");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn second_installer_is_store_busy() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let pause = env.root.path().join("pause");
    fs::create_dir(&pause).unwrap();
    let mut first = command(&env, &repo, APPLY);
    first
        .env("BLINDHUNK_TEST_INSTALL_PAUSE_DIR", &pause)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut first = first.spawn().unwrap();
    wait_for(&pause.join("paused"), &mut first);
    let before = manifest(&repo);
    refused(&env, &repo, APPLY, "store_busy");
    assert_eq!(manifest(&repo), before);
    fs::write(pause.join("resume"), "").unwrap();
    let first = plan(first.wait_with_output().unwrap());
    assert_eq!(first["applied"], true);
    assert_eq!(states(&env), ["committed"]);
}

#[test]
fn trust_state_untouched_and_prompt_expected() {
    let env = Env::new();
    copy_fixture("homes/customized", &env.home);
    let repo = doctor_mixed(&env);
    let trust = env.home.join(".fixturehost/trust.json");
    let trusted = |bytes: &[u8]| -> Vec<u8> {
        let mut lines = bytes.split_inclusive(|&b| b == b'\n');
        lines
            .find(|l| l.starts_with(b"trusted_projects"))
            .unwrap()
            .to_vec()
    };
    let before = (digest(&trust), trusted(&read(&env.home.join(TOML))));
    let args = [
        "install",
        "--host",
        "fixture-toml,fixture-json",
        "--scope",
        "user",
        "--yes",
        "--json",
    ];
    let applied = plan(run(&env, &repo, &args));
    assert_eq!(applied["host_trust_prompt"], "expected");
    assert_eq!(
        (digest(&trust), trusted(&read(&env.home.join(TOML)))),
        before
    );
    let none = plan(run(
        &env,
        &repo,
        &["install", "--host", "agents-md", "--json"],
    ));
    assert_eq!(none["host_trust_prompt"], "none");
}

#[test]
fn symlink_escape_is_unsafe_path() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let outside = env.root.path().join("outside");
    put(&outside.join("AGENTS.md"), b"other\n");
    put(&outside.join("settings.toml"), b"a = 1\n");
    let host = repo.join(".fixturehost");
    let agents = repo.join(AGENTS);
    let original = read(&agents);
    let cases: [(&Path, PathBuf); 4] = [
        (&agents, outside.join("AGENTS.md")),
        // A final link is refused even when it stays inside.
        (&agents, PathBuf::from("Cargo.toml")),
        (&host, outside.clone()),
        (&host, PathBuf::from("nowhere")),
    ];
    for (at, to) in cases {
        let _ = fs::remove_file(at);
        symlink(&to, at).unwrap();
        let before = (manifest(&repo), manifest(&outside));
        for args in [ALL, APPLY] {
            refused(&env, &repo, args, "unsafe_path");
        }
        assert_eq!((manifest(&repo), manifest(&outside)), before, "{to:?}");
        fs::remove_file(at).unwrap();
        if at == agents {
            fs::write(at, &original).unwrap();
        }
    }
    // A linked directory that stays inside the root is followed.
    fs::create_dir_all(repo.join("dotfiles/host")).unwrap();
    symlink("dotfiles/host", &host).unwrap();
    ok(run(&env, &repo, APPLY));
    assert!(repo.join("dotfiles/host/settings.toml").is_file());
}

#[test]
fn read_only_target_is_io_error() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let agents = repo.join(AGENTS);
    chmod(&agents, 0o444);
    let before = manifest(&repo);
    for args in [ALL, APPLY] {
        let error = refused(&env, &repo, args, "io_error");
        assert!(text(&error, "message").contains(AGENTS), "{error}");
    }
    assert_eq!(manifest(&repo), before);
    assert_eq!(mode(&agents), 0o444);
}

#[test]
fn killed_install_blocks_mutations_with_recovery_pending() {
    for (hook, renamed_before_n) in [("KILL_AFTER_RENAME", 0), ("KILL_BEFORE_RENAME", 1)] {
        for n in 1..=3 {
            let env = Env::new();
            let (repo, targets) = mixed(&env);
            let before: Vec<Option<Vec<u8>>> = targets.iter().map(|p| fs::read(p).ok()).collect();
            let mut cmd = command(&env, &repo, APPLY);
            cmd.env(format!("BLINDHUNK_TEST_INSTALL_{hook}"), n.to_string());
            let out = cmd.output().unwrap();
            assert_eq!(out.status.signal(), Some(6), "{hook}={n}: {out:?}");
            let changed: Vec<bool> = targets
                .iter()
                .zip(&before)
                .map(|(p, b)| fs::read(p).ok() != *b)
                .collect();
            let expected: Vec<bool> = (1..=3).map(|i| i <= n - renamed_before_n).collect();
            assert_eq!(changed, expected, "{hook}={n}");

            // Every temporary file on disk is one that the pending transaction names.
            let journaled = query(&env, "SELECT temp FROM files");
            for temp in temps(&repo) {
                let below = temp.to_str().unwrap().to_owned();
                assert!(journaled.contains(&vec![Some(below)]), "{temp:?}");
            }
            if renamed_before_n == 1 {
                assert_eq!(temps(&repo).len(), 1, "{hook}={n}");
            }

            let id = query(&env, "SELECT id FROM transactions")[0][0]
                .clone()
                .unwrap();
            let left = manifest(&repo);
            for args in [ALL, APPLY] {
                let error = refused(&env, &repo, args, "recovery_pending");
                assert_eq!(error["details"]["txn_id"], id.as_str());
                let paths: Vec<_> = targets.iter().map(|p| p.to_str().unwrap()).collect();
                assert_eq!(error["details"]["paths"], json!(paths), "{hook}={n}");
                let remedy = text(&error, "remedy");
                assert!(
                    remedy.contains("`blindhunk install repair`") && remedy.contains("--yes"),
                    "{error}"
                );
            }
            let out = run(&env, &repo, &["install"]);
            let printed = String::from_utf8(out.stderr).unwrap();
            assert!(printed.contains(&id), "{printed}");
            assert_eq!(manifest(&repo), left);
            assert_eq!(states(&env), ["pending"]);
            // The other scope has its own journal.
            ok(run(&env, &repo, &["install", "--scope", "user"]));
        }
    }
}

#[test]
fn hard_linked_target_is_unsafe_path() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let outside = env.root.path().join("outside.md");
    fs::hard_link(repo.join(AGENTS), &outside).unwrap();
    let before = (manifest(&repo), read(&outside));
    for args in [ALL, APPLY] {
        refused(&env, &repo, args, "unsafe_path");
    }
    assert_eq!((manifest(&repo), read(&outside)), before);
}

#[test]
fn install_over_edited_block_is_user_modified() {
    let env = Env::new();
    let (repo, targets) = mixed(&env);
    ok(run(
        &env,
        &repo,
        &["install", "--host", "fixture-toml", "--yes"],
    ));
    let installed = String::from_utf8(read(&targets[1])).unwrap();
    fs::write(&targets[1], installed.replace("mcp = true", "mcp = false")).unwrap();
    let edited = read(&targets[1]);
    let agents = read(&targets[0]);
    let args = ["install", "--host", "agents-md,fixture-toml", "--json"];
    let preview = run(&env, &repo, &args);
    assert_eq!(
        error(&preview, 3, "user_modified")["details"]["files"],
        json!([targets[1]])
    );
    assert_eq!(read(&targets[0]), agents);

    let out = run(
        &env,
        &repo,
        &[
            "install",
            "--host",
            "agents-md,fixture-toml",
            "--yes",
            "--json",
        ],
    );
    let failed = error(&out, 3, "user_modified");
    assert_eq!(failed["details"]["files"], json!([targets[1]]));
    assert!(
        text(&failed, "remedy").contains("`blindhunk install --host agents-md,fixture-toml`"),
        "{failed}"
    );
    let applied: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(applied["applied"], true);
    assert_eq!(action(&applied, TOML)["action"], "none");
    assert_eq!(action(&applied, TOML)["user_modified"], true);
    assert_ne!(read(&targets[0]), agents);
    assert_eq!(read(&targets[1]), edited);

    let out = run(&env, &repo, &["install", "--host", "fixture-toml", "--yes"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let printed = String::from_utf8(out.stderr).unwrap();
    let listed = format!("details.files:\n  {}", targets[1].display());
    assert!(printed.contains(&listed), "{printed}");
}

#[test]
fn core_worktree_redirect_is_refused() {
    let approve = ["config", "approve", "--json"];
    let refuse = |env: &Env, repo: &Path, args: &[&str]| {
        let out = run(env, repo, args);
        error(&out, 3, "git_failed");
    };
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configure(&repo, "");
    let other = env.root.path().join("other");
    put(&other.join(AGENTS), b"other\n");
    let manifests = |repo: &Path| (manifest(repo), manifest(&other), manifest(&env.home));

    git(
        &env,
        &repo,
        &["config", "core.worktree", other.to_str().unwrap()],
    );
    let before = manifests(&repo);
    for args in [APPLY, ALL, &approve] {
        refuse(&env, &repo, args);
    }
    assert_eq!(manifests(&repo), before);

    git(&env, &repo, &["config", "--unset", "core.worktree"]);
    git(&env, &repo, &["config", "core.bare", "true"]);
    let before = manifests(&repo);
    for args in [APPLY, &approve] {
        refuse(&env, &repo, args);
    }
    assert_eq!(manifests(&repo), before);

    git(&env, &repo, &["config", "core.bare", "false"]);
    fs::remove_file(env.bin.join("git")).unwrap();
    let before = manifests(&repo);
    for args in [APPLY, ALL] {
        refuse(&env, &repo, args);
    }
    assert_eq!(manifests(&repo), before);
    assert!(!env.blindhunk_home.exists());
}

/// `install … --yes` in text mode with `stdout`, which takes nothing: refused before any write.
fn unshown(env: &Env, repo: &Path, args: &[&str], stdout: Stdio) {
    let before = manifest(repo);
    let mut cmd = command(env, repo, args);
    let out = cmd.stdout(stdout).stderr(Stdio::piped()).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let printed = String::from_utf8(out.stderr).unwrap();
    assert!(printed.contains("nothing was applied"), "{printed}");
    let hosts = if args.contains(&"--host") {
        format!(" --host {HOSTS}")
    } else {
        String::new()
    };
    let rerun = format!("rerun `blindhunk install{hosts}`");
    assert!(printed.contains(&rerun), "{printed}");
    assert_eq!(manifest(repo), before);
    assert_eq!(states(env), Vec::<String>::new());
}

#[test]
fn a_plan_that_cannot_be_written_applies_nothing() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let text: &[&str] = &["install", "--yes"];
    unshown(&env, &repo, text, writer.into());
    match fs::OpenOptions::new().write(true).open("/dev/full") {
        Ok(full) => unshown(&env, &repo, text, full.into()),
        Err(_) => not_run("no /dev/full"),
    }
    // Open for reading only: Rust's `stdout` reports such a write as done.
    for args in [text, APPLY] {
        unshown(
            &env,
            &repo,
            args,
            fs::File::open("/dev/null").unwrap().into(),
        );
    }
    // Open for reading and writing, as a terminal is.
    let shown = env.root.path().join("shown");
    let both = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&shown)
        .unwrap();
    ok(command(&env, &repo, text).stdout(both).output().unwrap());
    let shown = fs::read_to_string(&shown).unwrap();
    assert!(shown.contains("APPLIED as transaction BH-TXN-"), "{shown}");
}

fn killed(env: &Env, cwd: &Path, args: &[&str]) {
    let mut cmd = command(env, cwd, args);
    let out = cmd
        .env("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(6), "{out:?}");
}

#[test]
fn a_pending_transaction_names_its_scope_command_and_worktree() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    killed(&env, &repo, &["install", "--scope", "user", "--yes"]);
    for (yes, running) in [(false, true), (true, false)] {
        let mut args = vec!["install", "--scope", "user", "--json"];
        args.extend(yes.then_some("--yes"));
        let error = refused(&env, &repo, &args, "recovery_pending");
        let message = text(&error, "message");
        for part in [
            "user scope",
            "`blindhunk install repair --scope user --yes`",
        ] {
            assert!(message.contains(part), "{error}");
        }
        assert_eq!(message.contains("still running"), running, "{error}");
        assert!(!message.contains(" in `"), "{error}");
        assert!(!message.contains("with HOME set to"), "{error}");
        assert_eq!(
            text(&error, "remedy"),
            "an interrupted install is pending (`details.txn_id`, `details.paths`); `blindhunk install repair --scope user` previews returning every file to the last committed state and `blindhunk install repair --scope user --yes` applies it (or `blindhunk doctor --fix --yes`), then rerun `blindhunk install --scope user`"
        );
    }

    // The files of the user scope are below another HOME: a directory does not reach them.
    let other = env.root.path().join("other-home");
    fs::create_dir(&other).unwrap();
    let mut cmd = command(&env, &repo, &["install", "--scope", "user", "--json"]);
    let elsewhere = error(
        &cmd.env("HOME", &other).output().unwrap(),
        3,
        "recovery_pending",
    );
    let message = text(&elsewhere, "message");
    let named = format!("its files are below `{}`", env.home.display());
    assert!(message.contains(&named), "{elsewhere}");
    assert!(!message.contains(" in `"), "{elsewhere}");

    // Linked worktrees share the journal of the project scope, not the files.
    let linked = env.root.path().canonicalize().unwrap().join("linked");
    git(
        &env,
        &repo,
        &["worktree", "add", "-q", linked.to_str().unwrap()],
    );
    killed(&env, &repo, &["install", "--yes"]);
    let here = refused(&env, &repo, ALL, "recovery_pending");
    let message = text(&here, "message");
    assert!(message.contains("project scope"), "{here}");
    assert!(
        message.contains("`blindhunk install repair --yes`"),
        "{here}"
    );
    assert!(!message.contains(" in `"), "{here}");
    let there = refused(&env, &linked, ALL, "recovery_pending");
    let named = format!(
        "`blindhunk install repair --yes` repairs it; its files are below `{}`",
        repo.display()
    );
    assert!(text(&there, "message").contains(&named), "{there}");
}

/// A trigger in every setup database of the store.
fn trigger(env: &Env, when: &str) {
    for db in databases(env) {
        let sql = format!("CREATE TRIGGER t BEFORE {when} BEGIN SELECT RAISE(ABORT, 'no'); END");
        Connection::open(db).unwrap().execute_batch(&sql).unwrap();
    }
}

#[test]
fn a_journal_that_cannot_be_written_says_what_may_be_pending() {
    // The intent: nothing is touched, and the transaction may be pending.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configure(&repo, "");
    ok(run(&env, &repo, &["config", "approve"]));
    trigger(&env, "INSERT ON transactions");
    let before = manifest(&repo);
    let refusal = refused(&env, &repo, APPLY, "store_error");
    let message = text(&refusal, "message");
    assert!(message.contains("may be pending"), "{refusal}");
    assert!(message.contains("`blindhunk install repair`"), "{refusal}");
    assert_eq!(manifest(&repo), before);
    assert_eq!(states(&env), Vec::<String>::new());

    // The commit, with every file written, and the abort, with every file put back. A commit
    // that failed may have reached the disk all the same.
    for (touch, code, state) in [
        (None, "store_error", "may be pending"),
        (Some("2"), "concurrent_edit", "may be pending"),
    ] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let user = ["install", "--scope", "user", "--yes", "--json"];
        ok(run(
            &env,
            &repo,
            &[
                "install",
                "--scope",
                "user",
                "--host",
                "fixture-toml",
                "--yes",
            ],
        ));
        fs::remove_file(env.home.join(TOML)).unwrap();
        trigger(&env, "UPDATE ON transactions");
        let mut cmd = command(&env, &repo, &user);
        if let Some(n) = touch {
            cmd.env("BLINDHUNK_TEST_INSTALL_TOUCH_BEFORE_RENAME", n);
        }
        let error = error(&cmd.output().unwrap(), 3, code);
        let message = text(&error, "message");
        for part in [
            state,
            "user scope",
            "`blindhunk install repair --scope user --yes`",
        ] {
            assert!(message.contains(part), "{error}");
        }
        assert!(
            text(&error, "remedy").contains("`blindhunk install repair --scope user --yes`"),
            "{error}"
        );
        assert!(
            text(&error, "remedy").starts_with("an interrupted install may be pending"),
            "{error}"
        );
        let id = query(&env, "SELECT id FROM transactions WHERE state = 'pending'");
        assert_eq!(error["details"]["txn_id"], id[0][0].as_deref().unwrap());
        assert_eq!(states(&env), ["committed", "pending"]);
    }
}

#[test]
fn a_journal_that_is_busy_leaves_nothing_pending() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let pause = env.root.path().join("pause");
    fs::create_dir(&pause).unwrap();
    let mut cmd = command(&env, &repo, APPLY);
    cmd.env("BLINDHUNK_TEST_INSTALL_PAUSE_DIR", &pause)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    wait_for(&pause.join("paused"), &mut child);
    let holder = Connection::open(databases(&env).remove(0)).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    fs::write(pause.join("resume"), "").unwrap();
    let out = child.wait_with_output().unwrap();
    let busy = error(&out, 2, "store_busy");
    assert!(!text(&busy, "message").contains("pending"), "{busy}");
}

#[test]
fn a_file_above_the_read_limit_is_refused() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let agents = repo.join(AGENTS);
    fs::write(&agents, "a".repeat(16 * 1024 * 1024 - 10)).unwrap();
    let before = manifest(&repo);
    for args in [ALL, APPLY] {
        let error = refused(&env, &repo, args, "io_error");
        let message = text(&error, "message");
        assert!(
            message.contains(AGENTS) && message.contains("16 MiB"),
            "{error}"
        );
    }
    assert_eq!(manifest(&repo), before);

    // A result of exactly the limit is read again.
    fs::write(&agents, "a\n").unwrap();
    let preview = ["install", "--host", "agents-md", "--yes", "--json"];
    ok(run(&env, &repo, &preview));
    let added = read(&agents).len() - 2;
    let limit = 16 * 1024 * 1024;
    put(&agents, ("a".repeat(limit - added - 1) + "\n").as_bytes());
    assert_eq!(plan(run(&env, &repo, &preview))["applied"], true);
    assert_eq!(read(&agents).len(), limit);
    let again = plan(run(&env, &repo, &preview));
    assert_eq!(kinds(&again), ["none"], "{again}");
}

#[test]
fn a_target_that_resolves_into_git_or_a_credential_path_is_unsafe_path() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let link = repo.join(".fixturehost");
    symlink(".git/hooks", &link).unwrap();
    fs::create_dir(env.home.join(".ssh")).unwrap();
    symlink(".ssh", env.home.join(".fixturehost")).unwrap();
    let user = ["install", "--scope", "user", "--yes", "--json"];
    let kept = |link_to: Option<&str>| {
        if let Some(to) = link_to {
            fs::remove_file(&link).unwrap();
            symlink(to, &link).unwrap();
        }
        let before = (manifest(&repo), manifest(&env.home));
        for args in [ALL, APPLY, &user] {
            refused(&env, &repo, args, "unsafe_path");
        }
        assert_eq!(
            (manifest(&repo), manifest(&env.home)),
            before,
            "{link_to:?}"
        );
    };
    kept(None);
    // `.ssh` is itself a link: what is kept is the directory it leads to.
    fs::rename(env.home.join(".ssh"), env.home.join("dot-ssh")).unwrap();
    symlink("dot-ssh", env.home.join(".ssh")).unwrap();
    // So is `.git`, or it is a file that names the directory.
    fs::rename(repo.join(".git"), repo.join("gitreal")).unwrap();
    symlink("gitreal", repo.join(".git")).unwrap();
    kept(Some(".git/hooks"));
    fs::remove_file(repo.join(".git")).unwrap();
    fs::write(repo.join(".git"), "gitdir: gitreal\n").unwrap();
    kept(Some("gitreal/hooks"));
    // A relative `gitdir:` is meant from the directory of the file, not from where one stands.
    fs::create_dir(repo.join("sub")).unwrap();
    refused(&env, &repo.join("sub"), APPLY, "unsafe_path");
    // In any case of its letters.
    fs::create_dir(repo.join(".GIT")).unwrap();
    kept(Some(".GIT"));

    // Ordinary links beside them stay accepted.
    let args = ["install", "--host", "fixture-json", "--json"];
    for to in ["dotfiles/fh", ".github", ".config/fh"] {
        fs::create_dir_all(repo.join(to)).unwrap();
        fs::remove_file(&link).unwrap();
        symlink(to, &link).unwrap();
        ok(run(&env, &repo, &args));
    }
    fs::remove_file(&link).unwrap();
    symlink(repo.join("dotfiles/fh"), &link).unwrap();
    ok(run(&env, &repo, &args));
    // A root that lies below such a directory is no target in it.
    let inner = env.root.path().canonicalize().unwrap().join("inner");
    for root in [repo.join("gitreal/inner"), inner.join(".ssh/inner")] {
        fs::create_dir_all(&root).unwrap();
        git(&env, &root, &["init", "-q"]);
        ok(run(&env, &root, &args));
    }
}

#[test]
fn every_kept_directory_is_compared_by_where_it_leads() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let kept = env.home.join("dot-kept");
    fs::create_dir_all(kept.join("hooks")).unwrap();
    fs::create_dir_all(env.home.join(".config")).unwrap();
    symlink("dot-kept", env.home.join(".fixturehost")).unwrap();
    let user = ["install", "--scope", "user", "--yes", "--json"];
    for name in [".aws", ".config/gh"] {
        symlink(&kept, env.home.join(name)).unwrap();
        let before = manifest(&env.home);
        refused(&env, &repo, &user, "unsafe_path");
        assert_eq!(manifest(&env.home), before, "{name}");
        fs::remove_file(env.home.join(name)).unwrap();
    }
    // HOME as a work tree whose `.git` file names a directory below it.
    fs::write(env.home.join(".git"), "gitdir: dot-kept\n").unwrap();
    refused(&env, &repo, &user, "unsafe_path");
}

#[test]
fn a_git_directory_that_contains_the_root_refuses_nothing() {
    let env = Env::new();
    let top = env.root.path().canonicalize().unwrap();
    // One level down: what holds a git directory is not trusted to hold the `git` to run.
    let wt = top.join("separate/store/wt");
    let init = ["init", "-q", "--separate-git-dir"];
    let store = top.join("separate/store");
    fs::create_dir(top.join("separate")).unwrap();
    let dirs = [store.to_str().unwrap(), wt.to_str().unwrap()];
    git(&env, &top, &[&init[..], &dirs[..]].concat());
    assert_eq!(plan(run(&env, &wt, APPLY))["applied"], true);

    // The same for HOME, which a `.git` file may name as its own git directory.
    let repo = doctor_mixed(&env);
    let user = [
        "install",
        "--scope",
        "user",
        "--host",
        "fixture-toml",
        "--json",
    ];
    for file in ["gitdir: .\n", "gitdir:\n"] {
        fs::write(env.home.join(".git"), file).unwrap();
        ok(run(&env, &repo, &user));
    }
}

#[test]
fn only_a_log_that_can_hold_something_is_a_leftover() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configure(&repo, "");
    ok(run(&env, &repo, &["config", "approve"]));
    let db = databases(&env).remove(0);
    let log = db.with_file_name("setup.sqlite-wal");
    let lose = || {
        for name in ["setup.sqlite", "setup.sqlite-wal", "setup.sqlite-shm"] {
            let _ = fs::remove_file(db.with_file_name(name));
        }
    };
    // An empty log, as a purge leaves it between its two removals.
    for args in [ALL, &["config", "approve"], APPLY] {
        lose();
        fs::write(&log, "").unwrap();
        ok(run(&env, &repo, args));
    }
    // A link counts as a log with content, wherever it leads.
    let empty = env.root.path().join("empty");
    fs::write(&empty, "").unwrap();
    for to in [env.root.path().join("gone"), empty] {
        lose();
        symlink(&to, &log).unwrap();
        for args in [ALL, APPLY] {
            let error = refused(&env, &repo, args, "store_error");
            assert!(
                text(&error, "message").contains("-wal is left beside"),
                "{to:?}: {error}"
            );
        }
    }
}

#[test]
fn a_store_that_cannot_be_examined_is_not_called_a_leftover() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configure(&repo, "");
    ok(run(&env, &repo, &["config", "approve"]));
    let db = databases(&env).remove(0);
    let dir = db.parent().unwrap();
    let log = db.with_file_name("setup.sqlite-wal");
    let user: &[&str] = &[
        "install",
        "--scope",
        "user",
        "--host",
        "fixture-toml",
        "--json",
    ];
    let user_yes = [user, &["--yes"]].concat();
    let check = |error: &Value, command: &str| {
        let message = text(error, "message");
        assert!(message.contains("cannot be examined"), "{error}");
        assert!(!message.contains("is left beside"), "{error}");
        let remedy = text(error, "remedy");
        assert!(remedy.contains("accessible"), "{error}");
        assert!(!remedy.contains("move the log"), "{error}");
        assert!(remedy.contains(command), "{error}");
    };
    // Only the database there, then only a log, beside no database.
    for (file, lost) in [(&db, false), (&log, true)] {
        if lost {
            fs::rename(&db, &log).unwrap();
        }
        let bytes = read(file);
        chmod(dir, 0o000);
        if file.symlink_metadata().is_ok() {
            chmod(dir, 0o700);
            return not_run("a directory of mode 0000 is searchable (root?)");
        }
        for args in [ALL, APPLY, user, &user_yes] {
            check(
                &refused(&env, &repo, args, "store_error"),
                "`blindhunk install",
            );
        }
        let approve = run(&env, &repo, &["config", "approve", "--json"]);
        check(
            &error(&approve, 3, "store_error"),
            "`blindhunk config approve`",
        );
        let explained = plan(run(&env, &repo, &["config", "explain", "--json"]));
        let reason = text(&explained["repo"], "reason");
        assert!(reason.contains("cannot be examined"), "{explained}");
        assert!(reason.contains("accessible"), "{explained}");
        assert!(!reason.contains("is left beside"), "{explained}");
        assert_eq!(mode(dir), 0o000);
        chmod(dir, 0o700);
        assert_eq!(read(file), bytes);
        if lost {
            let left = refused(&env, &repo, ALL, "store_error");
            assert!(
                text(&left, "message").contains("-wal is left beside"),
                "{left}"
            );
        } else {
            ok(run(&env, &repo, ALL));
        }
    }
    // A link to itself or to nowhere: a database that cannot be examined beside a log is not a
    // missing one, and it is the link that stands in the way, with the log and without it.
    let linked = |error: &Value, command: &str| {
        let message = text(error, "message");
        assert!(message.contains("setup.sqlite is a link"), "{error}");
        assert!(message.contains("(os error "), "{error}");
        assert!(!message.contains("is left beside"), "{error}");
        let remedy = text(error, "remedy");
        assert!(remedy.contains("move the link"), "{error}");
        assert!(!remedy.contains("accessible"), "{error}");
        assert!(remedy.contains(command), "{error}");
    };
    let held = read(&log);
    for target in ["setup.sqlite", "nowhere"] {
        symlink(target, &db).unwrap();
        fs::write(&log, &held).unwrap();
        for logged in [true, false] {
            if !logged {
                fs::remove_file(&log).unwrap();
            }
            let approve = run(&env, &repo, &["config", "approve", "--json"]);
            linked(
                &error(&approve, 3, "store_error"),
                "`blindhunk config approve`",
            );
            // `install` refuses a linked store before it looks at the log.
            let error = refused(&env, &repo, APPLY, "store_error");
            let message = text(&error, "message");
            assert!(
                message.contains("setup.sqlite is a symlink; move it aside"),
                "{error}"
            );
            assert_eq!(fs::read_link(&db).unwrap(), Path::new(target));
            assert!(!dir.join("nowhere").exists());
        }
        fs::remove_file(&db).unwrap();
    }
}

#[test]
fn the_shared_repository_directory_of_a_linked_worktree_takes_no_target() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let linked = env.root.path().canonicalize().unwrap().join("linked");
    let add = ["worktree", "add", "-q", linked.to_str().unwrap()];
    git(&env, &repo, &add);
    // The shared repository directory moved below the worktree, under a name of its own.
    let common = linked.join("common");
    fs::rename(repo.join(".git"), &common).unwrap();
    let own = common.join("worktrees/linked");
    fs::write(linked.join(".git"), format!("gitdir: {}\n", own.display())).unwrap();
    symlink("common", linked.join(".fixturehost")).unwrap();
    let args = ["install", "--host", "fixture-json", "--yes", "--json"];
    refused(&env, &linked, &args, "unsafe_path");
    assert!(!common.join("blindhunk.json").exists());
}

#[test]
fn a_leftover_log_beside_no_database_is_store_error() {
    let user: &[&str] = &["install", "--scope", "user", "--yes", "--json"];
    // The journal of each scope, and the approvals of the root under `--scope user`.
    for (install, emptied, under) in [
        (APPLY, true, APPLY),
        (APPLY, false, APPLY),
        (user, true, user),
        (user, false, user),
        (APPLY, true, user),
    ] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        killed(&env, &repo, install);
        let journal = if install == user { "user" } else { "roots" };
        let db = databases(&env)
            .into_iter()
            .find(|db| db.components().any(|part| part.as_os_str() == journal))
            .unwrap();
        let left = db.with_file_name("setup.sqlite-wal");
        assert!(left.metadata().unwrap().len() > 0);
        if emptied {
            fs::write(&db, "").unwrap();
        } else {
            fs::remove_file(&db).unwrap();
        }
        let before = (manifest(&repo), read(&left));
        let preview: Vec<&str> = under.iter().copied().filter(|a| *a != "--yes").collect();
        for args in [&preview[..], under] {
            let error = refused(&env, &repo, args, "store_error");
            assert!(
                text(&error, "message").contains("-wal is left beside"),
                "{error}"
            );
            assert!(text(&error, "remedy").contains("keep it"), "{error}");
        }
        assert_eq!(
            (manifest(&repo), read(&left)),
            before,
            "{install:?} {emptied}"
        );
    }
}

/// Runs `args` with no file allowed to grow past `bytes`: the kernel kills at the first longer
/// write, as a crash there would.
fn cut_off(env: &Env, cwd: &Path, args: &[&str], bytes: libc::rlim_t) {
    let limit = libc::rlimit {
        rlim_cur: bytes,
        rlim_max: bytes,
    };
    let mut cmd = command(env, cwd, args);
    // SAFETY: the hook only calls `signal` and `setrlimit`, which are async-signal-safe, and
    // allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            // An ignored SIGXFSZ is inherited, and the write would fail in place of the kill.
            let reset = libc::signal(libc::SIGXFSZ, libc::SIG_DFL) != libc::SIG_ERR;
            if reset && libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == 0 {
                return Ok(());
            }
            Err(std::io::Error::last_os_error())
        });
    }
    let out = cmd.output().unwrap();
    assert_eq!(out.status.signal(), Some(libc::SIGXFSZ), "{out:?}");
}

#[test]
fn an_install_that_dies_while_it_creates_its_database_can_be_rerun() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    // Short of the first header of the rollback journal that SQLite makes a new database with.
    cut_off(&env, &repo, APPLY, 511);
    let db = databases(&env).remove(0);
    assert_eq!(db.metadata().unwrap().len(), 0);
    assert!(db.with_file_name("setup.sqlite-journal").exists());
    ok(run(&env, &repo, ALL));
    assert_eq!(plan(run(&env, &repo, APPLY))["applied"], true);

    // An empty database with a journal of any content holds nothing.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    configure(&repo, "");
    ok(run(&env, &repo, &["config", "approve"]));
    let db = databases(&env).remove(0);
    for args in [&["config", "approve"][..], APPLY] {
        for name in ["setup.sqlite-wal", "setup.sqlite-shm"] {
            let _ = fs::remove_file(db.with_file_name(name));
        }
        fs::write(&db, "").unwrap();
        fs::write(db.with_file_name("setup.sqlite-journal"), [7; 512]).unwrap();
        ok(run(&env, &repo, args));
    }
}

#[test]
fn the_version_of_a_block_comes_from_its_marker() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let agents = repo.join(AGENTS);
    fs::write(&agents, "a\nb\n").unwrap();
    ok(run(
        &env,
        &repo,
        &["install", "--host", "agents-md", "--yes"],
    ));
    let installed = read(&agents);
    fs::write(&agents, [b"a\r\n", &installed[2..]].concat()).unwrap();
    let args = ["install", "--host", "agents-md", "--json"];
    let same = plan(run(&env, &repo, &args));
    assert_eq!(action(&same, AGENTS)["note"], Value::Null, "{same}");

    fs::write(&agents, "a\nb\n").unwrap();
    let mut cmd = command(&env, &repo, &["install", "--host", "agents-md", "--yes"]);
    ok(cmd
        .env("BLINDHUNK_TEST_ADAPTER_VERSION", "2")
        .output()
        .unwrap());
    let newer = plan(run(&env, &repo, &args));
    let note = text(action(&newer, AGENTS), "note");
    assert!(
        note.contains("newer blindhunk") && !note.contains("install update"),
        "{newer}"
    );
}

#[test]
fn kept_files_and_broken_markers_have_remedies_of_their_own() {
    // An edited block stays named beside a block of another version.
    let env = Env::new();
    let (repo, targets) = mixed(&env);
    let host = ["install", "--host", "fixture-toml", "--json"];
    ok(run(
        &env,
        &repo,
        &["install", "--host", "fixture-toml", "--yes"],
    ));
    let installed = String::from_utf8(read(&targets[1])).unwrap();
    fs::write(&targets[1], installed.replace("mcp = true", "mcp = false")).unwrap();
    let mut cmd = command(&env, &repo, &host);
    let out = cmd
        .env("BLINDHUNK_TEST_ADAPTER_VERSION", "2")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let listed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        text(action(&listed, TOML), "note").contains("does not match its marker"),
        "{listed}"
    );
    let kept = error(&out, 3, "user_modified");
    let remedy = text(&kept, "remedy");
    assert!(
        remedy.contains("nothing was written") && remedy.contains("both marker lines"),
        "{kept}"
    );
    assert!(!remedy.contains("processed"), "{kept}");

    // A file of BlindHunk's own has no marker lines.
    put(&repo.join(JSON), b"{}\n");
    for yes in [false, true] {
        let mut args = vec!["install", "--host", "fixture-json", "--json"];
        args.extend(yes.then_some("--yes"));
        let kept = error(&run(&env, &repo, &args), 3, "user_modified");
        assert!(
            text(&kept, "message").contains("differ from what install wrote"),
            "{kept}"
        );
        let remedy = text(&kept, "remedy");
        assert!(
            remedy.contains("aside") && !remedy.contains("marker"),
            "{kept}"
        );
        assert!(
            remedy.contains("`blindhunk install --host fixture-json`"),
            "{kept}"
        );
        assert_eq!(remedy.contains("processed"), yes, "{kept}");
    }

    put(
        &repo.join(AGENTS),
        b"<!-- >>> blindhunk:agents-md:main >>> -->\n",
    );
    let broken = refused(
        &env,
        &repo,
        &["install", "--host", "agents-md", "--json"],
        "config_invalid",
    );
    assert!(
        text(&broken, "remedy").starts_with("fix the file named in the message"),
        "{broken}"
    );

    // Neither does a file that a block cannot be added to, or one that would not read with it.
    let mut not_utf8 = b"caf".to_vec();
    not_utf8.push(0xe9);
    for (file, body) in [
        (AGENTS, &b"<!-- >>> blindhunk:agents-md:other >>> -->\n"[..]),
        (AGENTS, &not_utf8),
        (TOML, b"[editor\n"),
    ] {
        put(&repo.join(file), body);
        let host = if file == AGENTS {
            "agents-md"
        } else {
            "fixture-toml"
        };
        let args = ["install", "--host", host, "--json"];
        let refusal = error(&run(&env, &repo, &args), 3, "config_invalid");
        assert!(
            text(&refusal, "remedy").starts_with("fix the file named in the message"),
            "{refusal}"
        );
    }

    // An edited block and an edited file of BlindHunk's own, together.
    let env = Env::new();
    let (repo, targets) = mixed(&env);
    let both = ["install", "--host", "fixture-toml,fixture-json", "--json"];
    let mut apply = both.to_vec();
    apply.push("--yes");
    ok(run(&env, &repo, &apply));
    let installed = String::from_utf8(read(&targets[1])).unwrap();
    fs::write(&targets[1], installed.replace("mcp = true", "mcp = false")).unwrap();
    fs::write(&targets[2], "{}\n").unwrap();
    let kept = error(&run(&env, &repo, &both), 3, "user_modified");
    let remedy = text(&kept, "remedy");
    assert!(
        remedy.contains("both marker lines") && remedy.contains("aside"),
        "{kept}"
    );
}

/// The managed block of `agents-md` around a body that is not its own, with a marker that fits it.
fn foreign() -> Vec<u8> {
    block::render(Format::Markdown, "agents-md", "main", 1, "not ours\n", "\n")
}

#[test]
fn a_block_with_a_foreign_body_and_a_fitting_marker_is_never_passed_over() {
    let one = &["install", "--host", "agents-md", "--yes", "--json"];
    // Without a journal row: it stays, and the plan says so.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let held = [&b"mine\n\n"[..], &foreign()].concat();
    put(&repo.join(AGENTS), &held);
    let listed = plan(run(&env, &repo, one));
    let agents = action(&listed, AGENTS);
    assert_eq!(agents["action"], "none", "{listed}");
    let note = text(agents, "note");
    assert!(note.contains("no journal row records"), "{note}");
    assert_eq!(read(&repo.join(AGENTS)), held);

    // With a row that records another region: the user's edit.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    ok(run(&env, &repo, one));
    let ours = String::from_utf8(read(&repo.join(AGENTS))).unwrap();
    let start = ours.find("<!-- >>> blindhunk:").unwrap();
    let held = [&ours.as_bytes()[..start], &foreign()].concat();
    put(&repo.join(AGENTS), &held);
    let out = run(&env, &repo, one);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(error_object(&out.stderr)["error"]["code"], "user_modified");
    assert_eq!(read(&repo.join(AGENTS)), held);
}

#[test]
fn a_json_plan_that_stderr_does_not_take_applies_nothing() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let tree = manifest(&repo);
    let mut cmd = command(&env, &repo, APPLY);
    // Open for reading only.
    cmd.stderr(fs::File::open("/dev/null").unwrap());
    let out = cmd.stdout(Stdio::piped()).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(manifest(&repo), tree);
    assert_eq!(states(&env), Vec::<String>::new());
}
