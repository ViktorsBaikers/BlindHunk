#![cfg(all(unix, feature = "test-hooks"))]
//! `blindhunk install update|rollback|repair|uninstall` (REQ-013, REQ-015, REQ-017, DEC-055).

mod setup_support;

use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use rusqlite::Connection;
use serde_json::{Value, json};
use setup_support::{
    Env, command, confine, copy_fixture, doctor_mixed, error_object, git, manifest, only_plan,
    outside_regions,
};

const HOSTS: &str = "agents-md,fixture-toml,fixture-json";
const PROJECT: &[&str] = &["--host", HOSTS];
const USER: &[&str] = &["--host", "fixture-toml,fixture-json", "--scope", "user"];
const AGENTS_ONLY: &[&str] = &["--host", "agents-md"];
const AGENTS: &str = "AGENTS.md";
const TOML: &str = ".fixturehost/settings.toml";
const JSON: &str = ".fixturehost/blindhunk.json";
const USER_TOML: &str = "# mine\nmodel = \"m\"\n\n[editor]\ntab_width = 4\n";
const V2: (&str, &str) = ("BLINDHUNK_TEST_ADAPTER_VERSION", "2");
const BEFORE: &str = "BLINDHUNK_TEST_INSTALL_KILL_BEFORE_RENAME";
const AFTER: &str = "BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME";
const FAIL: &str = "BLINDHUNK_TEST_INSTALL_FAIL_AFTER_RENAME";

type Vars<'a> = &'a [(&'a str, &'a str)];

fn call(env: &Env, cwd: &Path, vars: Vars, args: &[&str]) -> Output {
    let mut cmd = command(env, cwd, args);
    cmd.envs(vars.iter().copied());
    cmd.output().expect("spawn blindhunk")
}

/// `blindhunk install <action> <host flags> --json`, with `--yes` when `yes`.
fn install(env: &Env, cwd: &Path, vars: Vars, action: &str, hosts: &[&str], yes: bool) -> Output {
    let mut args = vec!["install"];
    args.extend((!action.is_empty()).then_some(action));
    args.extend_from_slice(hosts);
    args.push("--json");
    args.extend(yes.then_some("--yes"));
    call(env, cwd, vars, &args)
}

/// The report of a command that exited 0 and said nothing on stderr but a plan that it applied.
fn ok(out: Output) -> Value {
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    only_plan(&out);
    serde_json::from_slice(&out.stdout).unwrap()
}

fn applied(env: &Env, cwd: &Path, vars: Vars, action: &str, hosts: &[&str]) -> Value {
    ok(install(env, cwd, vars, action, hosts, true))
}

/// The report, when one was written, and the error of a command that ended with `code`.
fn failed(out: Output, code: &str) -> (Value, Value) {
    let exit = if code == "store_busy" { 2 } else { 3 };
    assert_eq!(out.status.code(), Some(exit), "{out:?}");
    let body = error_object(&out.stderr);
    assert_eq!(body["error"]["code"], code, "{body}");
    let report = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (report, body["error"].clone())
}

fn killed(env: &Env, cwd: &Path, vars: Vars, action: &str, hosts: &[&str]) {
    let out = install(env, cwd, vars, action, hosts, true);
    assert_eq!(out.status.signal(), Some(6), "{out:?}");
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key}: {value}"))
}

fn notes(report: &Value) -> String {
    let notes = report["notes"].as_array().into_iter().flatten();
    let own = report["actions"].as_array().unwrap().iter();
    let own = own.filter_map(|a| a["note"].as_str());
    notes
        .filter_map(Value::as_str)
        .chain(own)
        .collect::<Vec<_>>()
        .join("\n")
}

fn action<'a>(report: &'a Value, rel: &str) -> &'a Value {
    let actions = report["actions"].as_array().unwrap();
    let found = actions.iter().find(|a| text(a, "path").ends_with(rel));
    found.unwrap_or_else(|| panic!("{rel}: {report}"))
}

fn read(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap()
}

fn string(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn put(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

/// Replaces `from`, which the file holds.
fn edit(path: &Path, from: &str, to: &str) {
    let text = string(path);
    assert!(text.contains(from), "{from}: {text}");
    put(path, text.replacen(from, to, 1));
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// The bytes and the mode of each file, `None` for one that is not there.
fn state(files: &[PathBuf]) -> Vec<Option<(String, u32)>> {
    files
        .iter()
        .map(|path| {
            let meta = fs::symlink_metadata(path).ok()?;
            Some((string(path), meta.mode() & 0o7777))
        })
        .collect()
}

/// A `doctor-mixed` repository with the user's own `settings.toml`, and its three targets.
fn mixed(env: &Env) -> (PathBuf, [PathBuf; 3]) {
    let repo = doctor_mixed(env);
    put(&repo.join(TOML), USER_TOML);
    chmod(&repo.join(TOML), 0o640);
    let targets = [AGENTS, TOML, JSON].map(|rel| repo.join(rel));
    (repo, targets)
}

/// The text without the block `id`, its marker lines and the blank line before it.
fn without_block(path: &Path, id: &str) {
    let text = string(path);
    let start = text.find(&format!(">>> blindhunk:{id} ")).unwrap();
    let start = text[..start].rfind('\n').map_or(0, |at| at + 1);
    let end = text.find(&format!("<<< blindhunk:{id} ")).unwrap();
    let end = end + text[end..].find('\n').unwrap() + 1;
    let head = &text[..start];
    let head = head.strip_suffix('\n').unwrap_or(head);
    put(path, format!("{head}{}", &text[end..]));
}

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

fn column(db: &Path, sql: &str) -> Vec<String> {
    let conn = Connection::open(db).unwrap();
    let mut statement = conn.prepare(sql).unwrap();
    let rows = statement.query_map([], |row| row.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

/// `kind state` of every transaction of the journal of `scope`, oldest first.
fn journal(env: &Env, scope: &str) -> Vec<String> {
    let db = databases(env)
        .into_iter()
        .find(|db| db.parent().unwrap().ends_with("user") == (scope == "user"));
    db.map_or_else(Vec::new, |db| {
        column(
            &db,
            "SELECT kind || ' ' || state FROM transactions ORDER BY rowid",
        )
    })
}

fn temps(dir: &Path) -> Vec<PathBuf> {
    let names = manifest(dir).into_keys();
    names
        .filter(|p| p.to_string_lossy().contains(".bh-tmp-"))
        .collect()
}

/// The sequence of AC-014 over `agents-md` in the repository and the two fixtures in the home.
fn ac04(env: &Env) {
    let repo = doctor_mixed(env);
    let home = manifest(&env.home);
    let tree = |repo: &Path| {
        let mut all = manifest(repo);
        all.retain(|path, _| !path.starts_with(".git"));
        all
    };
    let in_repo = tree(&repo);
    let files = [repo.join(AGENTS), env.home.join(TOML), env.home.join(JSON)];
    // What is outside the regions of each file that was there before.
    let originals: Vec<Option<Vec<u8>>> = files.iter().map(|f| fs::read(f).ok()).collect();
    let outside = |step: &str| {
        for (file, original) in files.iter().zip(&originals).take(2) {
            let Ok(now) = fs::read(file) else {
                assert!(original.is_none(), "{step}: {} is gone", file.display());
                continue;
            };
            let expected = original.clone().unwrap_or_default();
            assert_eq!(
                String::from_utf8_lossy(&outside_regions(&now)),
                String::from_utf8_lossy(&expected),
                "{step}: {}",
                file.display()
            );
        }
    };
    let scopes: [&[&str]; 2] = [AGENTS_ONLY, USER];
    let both = |vars: Vars, action: &str, step: &str| {
        for hosts in scopes {
            applied(env, &repo, vars, action, hosts);
        }
        outside(step);
    };

    both(&[], "", "install");
    let v1 = state(&files);
    let stamps = || {
        files
            .each_ref()
            .map(|f| fs::metadata(f).unwrap())
            .map(|m| (m.mtime(), m.mtime_nsec()))
    };
    let before = (stamps(), journal(env, "project"), journal(env, "user"));
    for hosts in scopes {
        let again = applied(env, &repo, &[], "", hosts);
        assert_eq!(again["txn_id"], Value::Null, "{again}");
        let actions = again["actions"].as_array().unwrap();
        assert!(actions.iter().all(|a| a["action"] == "none"), "{again}");
    }
    assert_eq!(
        before,
        (stamps(), journal(env, "project"), journal(env, "user"))
    );

    for hosts in scopes {
        killed(env, &repo, &[V2, (AFTER, "1")], "update", hosts);
        for mutating in ["", "update", "rollback", "uninstall"] {
            let out = install(env, &repo, &[V2], mutating, hosts, true);
            let (_, error) = failed(out, "recovery_pending");
            let remedy = text(&error, "remedy");
            assert!(remedy.contains("blindhunk install repair"), "{error}");
            let named = run_as(mutating, hosts);
            assert!(remedy.ends_with(&format!("then rerun {named}")), "{error}");
        }
    }
    outside("killed update");
    both(&[V2], "repair", "repair");
    assert_eq!(state(&files), v1, "repair");
    assert_eq!(temps(&repo), Vec::<PathBuf>::new());
    assert_eq!(temps(&env.home), Vec::<PathBuf>::new());

    both(&[V2], "update", "update");
    let v2 = state(&files);
    assert!(v2.iter().zip(&v1).all(|(a, b)| a != b), "{v2:?}");
    assert!(v2[0].as_ref().unwrap().0.contains("config explain"));
    both(&[V2], "rollback", "rollback");
    assert_eq!(state(&files), v1, "rollback");
    both(&[V2], "uninstall", "uninstall");
    // Every file that was there is as it was, and what install made is gone.
    assert_eq!(manifest(&env.home), home);
    assert_eq!(tree(&repo), in_repo);
}

#[test]
fn ac04_sequence_on_clean_home() {
    let env = Env::new();
    copy_fixture("homes/clean", &env.home);
    ac04(&env);
}

#[test]
fn ac04_sequence_on_customized_home() {
    let env = Env::new();
    copy_fixture("homes/customized", &env.home);
    ac04(&env);
}

#[test]
fn journal_kinds_in_order_with_aborted_update() {
    let env = Env::new();
    ac04(&env);
    let expected = [
        "install committed",
        "update aborted",
        "repair committed",
        "update committed",
        "rollback committed",
        "uninstall committed",
    ];
    assert_eq!(journal(&env, "project"), expected);
    assert_eq!(journal(&env, "user"), expected);
}

#[test]
fn rollback_twice_is_rollback_unavailable() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = state(&files);
    applied(&env, &repo, &[], "", PROJECT);
    applied(&env, &repo, &[V2], "update", PROJECT);
    applied(&env, &repo, &[V2], "rollback", PROJECT);
    let before = (state(&files), journal(&env, "project"));
    for yes in [false, true] {
        let out = install(&env, &repo, &[V2], "rollback", PROJECT, yes);
        let (report, error) = failed(out, "rollback_unavailable");
        assert_eq!(report, Value::Null);
        assert!(
            text(&error, "remedy").ends_with(&format!("then {}", run_as("rollback", PROJECT))),
            "{error}"
        );
    }
    assert_eq!(before, (state(&files), journal(&env, "project")));
    assert!(state(&files) != original);
}

#[test]
fn rollback_target_rule_after_uninstall_and_update() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = state(&files);
    // Nothing yet: nothing to do, and no transaction.
    let report = applied(&env, &repo, &[], "rollback", PROJECT);
    let way = format!("{} installs it", run_as("", PROJECT));
    assert!(notes(&report).contains(&way), "{report}");
    assert_eq!(journal(&env, "project"), Vec::<String>::new());

    applied(&env, &repo, &[], "", PROJECT);
    applied(&env, &repo, &[], "uninstall", PROJECT);
    assert_eq!(state(&files), original);
    let out = install(&env, &repo, &[], "rollback", PROJECT, true);
    failed(out, "rollback_unavailable");
    assert_eq!(state(&files), original);
    assert_eq!(journal(&env, "project").len(), 2);

    applied(&env, &repo, &[], "", PROJECT);
    let v1 = state(&files);
    applied(&env, &repo, &[V2], "update", PROJECT);
    applied(&env, &repo, &[V2], "rollback", PROJECT);
    applied(&env, &repo, &[V2], "update", PROJECT);
    // The newest update is the one that goes back.
    let report = applied(&env, &repo, &[V2], "rollback", PROJECT);
    assert_eq!(action(&report, AGENTS)["action"], "replace-block");
    assert_eq!(state(&files), v1);
    // A rollback of the install removes what it wrote and what it created.
    applied(&env, &repo, &[], "uninstall", PROJECT);
    applied(&env, &repo, &[], "", PROJECT);
    applied(&env, &repo, &[], "rollback", PROJECT);
    assert_eq!(state(&files), original);
}

#[test]
fn rollback_of_some_hosts_names_the_others() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = state(&files);
    applied(&env, &repo, &[], "", PROJECT);
    let installed = state(&files);
    let report = applied(&env, &repo, &[], "rollback", AGENTS_ONLY);
    let notes = notes(&report);
    assert!(
        notes.contains("also changed fixture-toml, fixture-json"),
        "{report}"
    );
    assert_eq!(state(&files)[0], original[0]);
    assert_eq!(state(&files)[1..], installed[1..]);
}

#[test]
fn uninstall_keeps_user_modified_files() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let [agents, toml, separate] = &files;
    applied(&env, &repo, &[], "", PROJECT);
    edit(toml, "blindhunk_mcp = true", "blindhunk_mcp = false");
    edit(agents, "<!-- <<< blindhunk:agents-md:main <<< -->\n", "");
    let edited = state(&files);
    let (report, error) = failed(
        install(&env, &repo, &[], "uninstall", PROJECT, false),
        "user_modified",
    );
    assert!(text(&error, "remedy").starts_with("nothing was written"));
    assert_eq!(report["applied"], false);
    assert_eq!(state(&files), edited);

    let printed = call(
        &env,
        &repo,
        &[],
        &["install", "uninstall", "--host", HOSTS, "--yes"],
    );
    assert_eq!(printed.status.code(), Some(3), "{printed:?}");
    let out = String::from_utf8(printed.stdout).unwrap();
    let err = String::from_utf8(printed.stderr).unwrap();
    for kept in [agents, toml] {
        assert!(out.contains(kept.to_str().unwrap()), "{out}");
    }
    assert_eq!(out.matches("user_modified, kept: ").count(), 2, "{out}");
    assert!(
        out.contains("3 file(s) processed, 2 of them kept unchanged"),
        "{out}"
    );
    assert!(err.contains("2 file(s) were edited"), "{err}");
    assert!(err.contains("with both marker lines"), "{err}");
    let rerun = format!("then rerun {}", run_as("uninstall", PROJECT));
    assert!(err.contains(&rerun), "{err}");
    // The edited files stay byte for byte, the other region is removed.
    assert_eq!(state(&files)[..2], edited[..2]);
    assert!(!separate.exists());
    // The way out: the blocks go by hand, and the command ends.
    put(agents, "mine\n");
    put(toml, USER_TOML);
    let report = applied(&env, &repo, &[], "uninstall", PROJECT);
    let again = run_as("repair", PROJECT);
    assert!(notes(&report).contains(&again), "{report}");
}

#[test]
fn outside_region_edit_survives_uninstall() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = read(&files[0]);
    applied(&env, &repo, &[], "", AGENTS_ONLY);
    let mut now = read(&files[0]);
    now.extend_from_slice(b"appended by the user\n");
    put(&files[0], now);
    let report = applied(&env, &repo, &[], "uninstall", AGENTS_ONLY);
    assert_eq!(action(&report, AGENTS)["action"], "remove-block");
    let expected = [&original[..], b"\nappended by the user\n"].concat();
    assert_eq!(
        String::from_utf8(read(&files[0])).unwrap(),
        String::from_utf8(expected).unwrap()
    );
}

#[test]
fn uninstall_one_host_leaves_others() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    applied(&env, &repo, &[], "", PROJECT);
    let installed = state(&files);
    let rows = |adapter: &str| {
        column(
            &databases(&env)[0],
            &format!(
                "SELECT t.kind || ' ' || f.path FROM files f JOIN transactions t ON t.id = f.txn \
                 WHERE f.adapter = '{adapter}' ORDER BY f.rowid"
            ),
        )
    };
    let others = (rows("agents-md"), rows("fixture-toml"));
    let report = applied(&env, &repo, &[], "uninstall", &["--host", "fixture-json"]);
    assert_eq!(report["actions"].as_array().unwrap().len(), 1, "{report}");
    assert_eq!(action(&report, JSON)["action"], "delete");
    assert_eq!(state(&files)[..2], installed[..2]);
    assert!(!files[2].exists());
    assert_eq!(others, (rows("agents-md"), rows("fixture-toml")));
    let gone = rows("fixture-json");
    assert!(gone.last().unwrap().starts_with("uninstall "), "{gone:?}");
    // Without `--host` every installed host goes.
    applied(&env, &repo, &[], "uninstall", &[]);
    assert_eq!(string(&files[1]), USER_TOML);
    let report = applied(&env, &repo, &[], "uninstall", &[]);
    assert!(notes(&report).contains("nothing is installed here"));
    assert_eq!(report["txn_id"], Value::Null);
}

#[test]
fn deleted_target_repair_recreates_and_uninstall_skips() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    applied(&env, &repo, &[], "", PROJECT);
    let installed = state(&files);
    // Nothing to repair: no transaction.
    let report = applied(&env, &repo, &[], "repair", PROJECT);
    assert!(notes(&report).contains("nothing to repair"), "{report}");
    assert!(!notes(&report).contains("another journal"), "{report}");
    assert_eq!(journal(&env, "project").len(), 1);

    fs::remove_dir_all(repo.join(".fixturehost")).unwrap();
    fs::remove_file(&files[0]).unwrap();
    let report = applied(&env, &repo, &[], "repair", PROJECT);
    for rel in [AGENTS, TOML, JSON] {
        assert_ne!(action(&report, rel)["action"], "none", "{report}");
        let note = text(action(&report, rel), "note");
        assert_eq!(note, "an install at this path recorded it", "{report}");
    }
    assert_eq!(report["host_trust_prompt"], "expected");
    let now = state(&files);
    // The user's lines of the deleted files are gone with them; the blocks are back.
    assert_eq!(now[2], installed[2]);
    assert!(
        now[0]
            .as_ref()
            .unwrap()
            .0
            .contains("blindhunk:agents-md:main")
    );
    for id in ["fixture-toml:core", "fixture-toml:hooks"] {
        assert!(now[1].as_ref().unwrap().0.contains(id), "{now:?}");
    }
    assert_eq!(journal(&env, "project")[1], "repair committed");

    fs::remove_file(&files[2]).unwrap();
    let report = applied(&env, &repo, &[], "uninstall", PROJECT);
    let creates = format!(
        "the file is not there; {} creates it",
        run_as("repair", PROJECT)
    );
    assert!(notes(&report).contains(&creates), "{report}");
    assert_eq!(action(&report, JSON)["action"], "none");
    assert!(files.iter().all(|f| !f.exists()), "{:?}", state(&files));
    assert!(!repo.join(".fixturehost").exists());
}

#[test]
fn deleted_block_in_kept_file_uninstall_skips() {
    for command in ["update", "rollback", "uninstall"] {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        applied(&env, &repo, &[], "", PROJECT);
        if command == "rollback" {
            applied(&env, &repo, &[V2], "update", PROJECT);
        }
        let vars: Vars = if command == "uninstall" { &[] } else { &[V2] };
        without_block(&files[1], "fixture-toml:hooks");
        let report = applied(&env, &repo, vars, command, PROJECT);
        let notes = notes(&report);
        let creates = format!(
            "block `fixture-toml:hooks` is not there; {} creates it",
            run_as("repair", PROJECT)
        );
        assert!(notes.contains(&creates), "{command}: {report}");
        assert_eq!(action(&report, TOML)["user_modified"], false, "{report}");
        let now = string(&files[1]);
        assert!(!now.contains("fixture-toml:hooks"), "{command}: {now}");
        assert_eq!(
            now.contains("fixture-toml:core"),
            command != "uninstall",
            "{command}: {now}"
        );
        // `repair` creates it again, and after that the journal holds what the file holds.
        let report = applied(&env, &repo, vars, "repair", PROJECT);
        assert_eq!(action(&report, TOML)["action"], "insert-block", "{report}");
        assert!(
            string(&files[1]).contains("fixture-toml:hooks"),
            "{command}"
        );
        applied(&env, &repo, &[V2], "uninstall", PROJECT);
        assert_eq!(string(&files[1]), USER_TOML, "{command}");
    }
}

#[test]
fn one_marker_line_left_is_user_modified_for_every_command() {
    for command in ["update", "rollback", "repair", "uninstall"] {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        applied(&env, &repo, &[], "", PROJECT);
        if command == "rollback" {
            applied(&env, &repo, &[V2], "update", PROJECT);
        }
        edit(&files[1], "# <<< blindhunk:fixture-toml:hooks <<<\n", "");
        let kept = read(&files[1]);
        let out = install(&env, &repo, &[V2], command, PROJECT, true);
        let (report, error) = failed(out, "user_modified");
        let toml = action(&report, TOML);
        assert_eq!(toml["user_modified"], true, "{command}: {report}");
        let listed = error["details"]["files"].as_array().unwrap();
        assert_eq!(listed, &[json!(files[1].to_str().unwrap())], "{command}");
        assert_eq!(read(&files[1]), kept, "{command}");
        let remedy = text(&error, "remedy");
        // A rollback that wrote names the host whose file it kept.
        let hosts: &[&str] = if command == "rollback" {
            &["--host", "fixture-toml"]
        } else {
            PROJECT
        };
        assert!(remedy.contains(&run_as(command, hosts)), "{remedy}");
    }
}

#[test]
fn an_edited_separate_file_is_never_written_over() {
    for command in ["update", "rollback", "repair", "uninstall"] {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        installed(&env, &repo, &files);
        if command == "rollback" {
            applied(&env, &repo, &[V2], "update", PROJECT);
        }
        put(&files[2], "{\"mine\": true}\n");
        let out = install(&env, &repo, &[V2], command, PROJECT, true);
        let (report, _) = failed(out, "user_modified");
        assert_eq!(action(&report, JSON)["user_modified"], true, "{command}");
        assert_eq!(string(&files[2]), "{\"mine\": true}\n", "{command}");
    }
    // Edited while the update that replaced it is pending.
    let env = Env::new();
    let (repo, files) = mixed(&env);
    update_killed(&env, &repo, &files);
    put(&files[2], "{\"mine\": true}\n");
    let out = install(&env, &repo, &[V2], "repair", PROJECT, true);
    failed(out, "user_modified");
    assert_eq!(string(&files[2]), "{\"mine\": true}\n");
}

/// Not the file that install wrote any more, although nothing of the user's is in it.
#[test]
fn a_created_file_that_changed_is_emptied_but_not_deleted() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    applied(&env, &repo, &[], "", PROJECT);
    without_block(&repo.join(TOML), "fixture-toml:hooks");
    applied(&env, &repo, &[], "uninstall", PROJECT);
    assert_eq!(read(&repo.join(TOML)), b"");
}

#[test]
fn text_that_was_added_before_an_update_is_never_deleted() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    fs::remove_file(repo.join(AGENTS)).unwrap();
    let files = [AGENTS, TOML, JSON].map(|rel| repo.join(rel));
    let created = applied(&env, &repo, &[], "", PROJECT);
    assert_eq!(action(&created, AGENTS)["action"], "create");
    for file in &files[..2] {
        let mut now = string(file);
        now.push_str("# the user's line\n");
        put(file, now);
    }
    applied(&env, &repo, &[V2], "update", PROJECT);
    applied(&env, &repo, &[V2], "uninstall", PROJECT);
    for file in &files[..2] {
        assert!(string(file).contains("# the user's line\n"), "{file:?}");
        assert!(!string(file).contains("blindhunk:"), "{file:?}");
    }
    assert!(!files[2].exists());
    // The same files without the lines are gone, and so is the directory.
    for file in &files[..2] {
        fs::remove_file(file).unwrap();
    }
    fs::remove_dir(repo.join(".fixturehost")).unwrap();
    applied(&env, &repo, &[], "", PROJECT);
    applied(&env, &repo, &[V2], "update", PROJECT);
    applied(&env, &repo, &[V2], "uninstall", PROJECT);
    assert!(files.iter().all(|f| !f.exists()), "{:?}", state(&files));
    assert!(!repo.join(".fixturehost").exists());

    // A file of the user's, emptied of everything by no one, stays even when it was empty.
    put(&files[0], "");
    applied(&env, &repo, &[], "", AGENTS_ONLY);
    applied(&env, &repo, &[], "uninstall", AGENTS_ONLY);
    assert_eq!(read(&files[0]), b"");
    // So does one that the user made where install's was.
    fs::remove_file(&files[0]).unwrap();
    applied(&env, &repo, &[], "", AGENTS_ONLY);
    put(&files[0], "");
    applied(&env, &repo, &[], "", AGENTS_ONLY);
    applied(&env, &repo, &[], "uninstall", AGENTS_ONLY);
    assert_eq!(read(&files[0]), b"");
}

#[test]
fn removing_each_region_restores_original_bytes() {
    let crlf = "# mine\r\nmodel = \"m\"\r\n\r\n[editor]\r\ntab_width = 4";
    for (rel, host, original) in [
        (AGENTS, "agents-md", "# Notes\n\nno final line end"),
        (TOML, "fixture-toml", crlf),
        (TOML, "fixture-toml", "a = 1\n"),
        (TOML, "fixture-toml", "[t]\na = 1\n"),
        (AGENTS, "agents-md", "lf\n\n"),
        (AGENTS, "agents-md", "\u{feff}bom"),
    ] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let file = repo.join(rel);
        put(&file, original);
        chmod(&file, 0o640);
        let before = state(std::slice::from_ref(&file));
        let hosts = ["--host", host];
        for steps in [
            &["", "uninstall"][..],
            &["", "rollback"],
            &["", "update", "uninstall"],
            &["", "update", "rollback", "uninstall"],
        ] {
            for step in steps {
                applied(&env, &repo, &[V2], step, &hosts);
            }
            assert_eq!(
                state(std::slice::from_ref(&file)),
                before,
                "{rel} {steps:?}"
            );
        }
    }
}

#[test]
fn update_and_uninstall_keep_trust_state() {
    let env = Env::new();
    copy_fixture("homes/customized", &env.home);
    let (repo, _) = mixed(&env);
    let kept = [".fixturehost/trust.json", ".fixturehost/credentials.json"];
    let kept = kept.map(|rel| env.home.join(rel));
    let settings = env.home.join(TOML);
    let trusted = |settings: &Path| {
        let text = string(settings);
        let line = text.lines().find(|l| l.starts_with("trusted_projects"));
        line.map(str::to_owned)
    };
    let before = (state(&kept), trusted(&settings));
    assert!(before.1.is_some());
    applied(&env, &repo, &[], "", USER);
    for step in ["update", "rollback", "update", "repair", "uninstall"] {
        let report = applied(&env, &repo, &[V2], step, USER);
        match step {
            "update" => assert_eq!(report["host_trust_prompt"], "expected", "{report}"),
            // It writes no block that the host has to trust (REQ-019).
            "uninstall" => assert_eq!(report["host_trust_prompt"], "none", "{report}"),
            // The version that it restores.
            "rollback" => {
                assert_eq!(report["hosts"][0]["version"], 1, "{report}");
                assert_eq!(report["host_trust_prompt"], "expected", "{report}");
            }
            _ => {}
        }
        assert_eq!((state(&kept), trusted(&settings)), before, "{step}");
    }
}

#[test]
fn killed_before_rename_repair_sweeps_temp() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = state(&files);
    killed(&env, &repo, &[(BEFORE, "1")], "", PROJECT);
    assert_eq!(temps(&repo).len(), 1);
    // Without git the root is a guess, and nothing is done.
    let git_link = env.bin.join("git");
    let aside = env.bin.join("git-aside");
    fs::rename(&git_link, &aside).unwrap();
    let before = (manifest(&repo), manifest(&env.blindhunk_home));
    let out = install(&env, &repo, &[], "repair", PROJECT, true);
    let (_, error) = failed(out, "git_failed");
    assert!(
        text(&error, "remedy").contains(&run_as("repair", PROJECT)),
        "{error}"
    );
    assert_eq!(before, (manifest(&repo), manifest(&env.blindhunk_home)));
    fs::rename(&aside, &git_link).unwrap();
    // The preview names the temporary file that `--yes` removes.
    let preview = ok(install(&env, &repo, &[], "repair", PROJECT, false));
    let temp = repo.join(&temps(&repo)[0]).display().to_string();
    let removes = format!("`--yes` removes the temporary file `{temp}`");
    assert!(notes(&preview).contains(&removes), "{preview}");
    applied(&env, &repo, &[], "repair", PROJECT);
    assert_eq!(temps(&repo), Vec::<PathBuf>::new());
    assert_eq!(state(&files), original);
    assert_eq!(
        journal(&env, "project"),
        ["install aborted", "repair committed"]
    );
}

/// The state that each command of the table starts in, and the command itself.
type Prepare = fn(&Env, &Path, &[PathBuf; 3]);

struct Case {
    name: &'static str,
    command: &'static str,
    prepare: Prepare,
    /// Of a `repair` after a killed command: what was there before that command.
    before: Option<Prepare>,
}

fn appended(env: &Env, repo: &Path, files: &[PathBuf; 3]) {
    installed(env, repo, files);
    let mut now = read(&files[0]);
    now.extend_from_slice(b"appended by the user\n");
    put(&files[0], now);
}

fn appended_killed(env: &Env, repo: &Path, files: &[PathBuf; 3]) {
    appended(env, repo, files);
    killed(env, repo, &[(AFTER, "3")], "uninstall", PROJECT);
}

fn installed(env: &Env, repo: &Path, _: &[PathBuf; 3]) {
    applied(env, repo, &[], "", PROJECT);
}

fn updated(env: &Env, repo: &Path, files: &[PathBuf; 3]) {
    installed(env, repo, files);
    applied(env, repo, &[V2], "update", PROJECT);
}

/// Every file of the install is one that it creates.
fn created(env: &Env, repo: &Path, files: &[PathBuf; 3]) {
    fs::remove_file(&files[0]).unwrap();
    fs::remove_file(&files[1]).unwrap();
    installed(env, repo, files);
}

fn update_killed(env: &Env, repo: &Path, files: &[PathBuf; 3]) {
    installed(env, repo, files);
    killed(env, repo, &[V2, (AFTER, "3")], "update", PROJECT);
}

fn uninstall_killed(env: &Env, repo: &Path, files: &[PathBuf; 3]) {
    installed(env, repo, files);
    killed(env, repo, &[(AFTER, "3")], "uninstall", PROJECT);
}

fn files_deleted(env: &Env, repo: &Path, files: &[PathBuf; 3]) {
    installed(env, repo, files);
    for file in files {
        fs::remove_file(file).unwrap();
    }
}

const CASES: &[Case] = &[
    Case {
        name: "update",
        command: "update",
        prepare: installed,
        before: None,
    },
    Case {
        name: "rollback of an update",
        command: "rollback",
        prepare: updated,
        before: None,
    },
    Case {
        name: "rollback of an install",
        command: "rollback",
        prepare: installed,
        before: None,
    },
    Case {
        name: "uninstall of edited files",
        command: "uninstall",
        prepare: installed,
        before: None,
    },
    Case {
        name: "uninstall of created files",
        command: "uninstall",
        prepare: created,
        before: None,
    },
    Case {
        name: "repair of an update",
        command: "repair",
        prepare: update_killed,
        before: Some(installed),
    },
    Case {
        name: "repair of an uninstall",
        command: "repair",
        prepare: uninstall_killed,
        before: Some(installed),
    },
    Case {
        name: "repair of deleted files",
        command: "repair",
        prepare: files_deleted,
        before: None,
    },
    Case {
        name: "uninstall with text after a block",
        command: "uninstall",
        prepare: appended,
        before: None,
    },
    Case {
        name: "repair of an uninstall with text after a block",
        command: "repair",
        prepare: appended_killed,
        before: Some(appended),
    },
];

#[test]
fn every_interruption_leaves_old_or_new_bytes_and_repair_returns_the_committed_state() {
    let hooks = [BEFORE, AFTER, FAIL];
    let mut ran = 0;
    for case in CASES {
        for hook in hooks {
            for n in ["1", "2", "3"] {
                if hook == FAIL && n != "3" {
                    continue;
                }
                ran += 1;
                interrupted(case, hook, n);
            }
        }
    }
    assert_eq!(ran, CASES.len() * 7);
}

fn interrupted(case: &Case, hook: &str, n: &str) {
    let label = format!("{}, {hook}={n}", case.name);
    // The state before the command and the one that it ends in when nothing stops it.
    let run_to = |finish: bool| {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        (case.prepare)(&env, &repo, &files);
        if finish {
            applied(&env, &repo, &[V2], case.command, PROJECT);
        }
        state(&files)
    };
    let new = run_to(true);
    let returned = case.before.map(|before| {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        before(&env, &repo, &files);
        state(&files)
    });
    let env = Env::new();
    let (repo, files) = mixed(&env);
    (case.prepare)(&env, &repo, &files);
    let old = state(&files);
    let out = install(&env, &repo, &[V2, (hook, n)], case.command, PROJECT, true);
    if hook == FAIL {
        let body = error_object(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{label}: {out:?}");
        assert_eq!(body["error"]["code"], "io_error", "{label}: {body}");
    } else {
        assert_eq!(out.status.signal(), Some(6), "{label}: {out:?}");
    }
    let now = state(&files);
    for ((now, old), new) in now.iter().zip(&old).zip(&new) {
        assert!(now == old || now == new, "{label}: {now:?}");
    }
    let pending = journal(&env, "project")
        .iter()
        .filter(|txn| txn.ends_with(" pending"))
        .count();
    // An error that could be undone leaves nothing pending, one in `repair` keeps what was.
    let undone = hook == FAIL && !case.name.starts_with("repair of an");
    assert_eq!(pending, usize::from(!undone), "{label}");
    if pending > 0 {
        let out = install(&env, &repo, &[V2], "uninstall", PROJECT, true);
        let (_, error) = failed(out, "recovery_pending");
        assert!(error["details"]["paths"].is_array(), "{label}: {error}");
    }
    // A preview of `repair` reads every interrupted state without an error and writes nothing.
    let before = manifest(env.root.path());
    let preview = install(&env, &repo, &[V2], "repair", PROJECT, false);
    assert_eq!(preview.status.code(), Some(0), "{label}: {preview:?}");
    assert_eq!(manifest(env.root.path()), before, "{label}");
    applied(&env, &repo, &[V2], "repair", PROJECT);
    // The last committed state: a pending transaction is not part of it, `repair` of deleted
    // files ends in what it writes.
    let committed = match &returned {
        Some(before) => before,
        None if case.command == "repair" => &new,
        None => &old,
    };
    assert_eq!(&state(&files), committed, "{label}");
    assert_eq!(temps(&repo), Vec::<PathBuf>::new(), "{label}");
    let ends = journal(&env, "project");
    assert!(
        ends.iter().all(|txn| !txn.ends_with(" pending")),
        "{label}: {ends:?}"
    );
    // The command that was interrupted runs through afterwards.
    if case.command != "repair" {
        applied(&env, &repo, &[V2], case.command, PROJECT);
        assert_eq!(state(&files), new, "{label}");
    }
}

#[test]
fn a_killed_repair_is_repeated_until_it_ends() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    update_killed(&env, &repo, &files);
    for (hook, n) in [(BEFORE, "1"), (AFTER, "2"), (BEFORE, "3")] {
        killed(&env, &repo, &[(hook, n)], "repair", PROJECT);
    }
    applied(&env, &repo, &[], "repair", PROJECT);
    let original = {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        installed(&env, &repo, &files);
        state(&files)
    };
    assert_eq!(state(&files), original);
    assert_eq!(temps(&repo), Vec::<PathBuf>::new());
}

/// What another program writes between the plan and the rename or unlink is never lost.
#[test]
fn an_edit_between_plan_and_write_is_kept() {
    for (prepare, n) in [
        (installed as fn(&Env, &Path, &[PathBuf; 3]), 2),
        (created, 3),
    ] {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        prepare(&env, &repo, &files);
        let before = state(&files);
        let n = n.to_string();
        let vars: Vars = &[("BLINDHUNK_TEST_INSTALL_TOUCH_BEFORE_RENAME", &n)];
        let out = install(&env, &repo, vars, "uninstall", PROJECT, true);
        failed(out, "concurrent_edit");
        let touched = if n == "2" { 1 } else { 2 };
        for (at, (now, old)) in state(&files).iter().zip(&before).enumerate() {
            let mut expected = old.clone().unwrap();
            if at == touched {
                expected.0.push('\n');
            }
            assert_eq!(now.as_ref(), Some(&expected), "{n}: {at}");
        }
        let ends = journal(&env, "project");
        assert_eq!(ends.last().unwrap(), "uninstall aborted");
    }
}

#[test]
fn previews_of_the_four_commands_write_nothing() {
    for command in ["update", "rollback", "repair", "uninstall"] {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        installed(&env, &repo, &files);
        if command == "rollback" {
            applied(&env, &repo, &[V2], "update", PROJECT);
        } else if command == "repair" {
            killed(&env, &repo, &[V2, (BEFORE, "2")], "update", PROJECT);
        }
        let before = manifest(env.root.path());
        let report = ok(install(&env, &repo, &[V2], command, PROJECT, false));
        assert_eq!(report["applied"], false);
        let printed = call(&env, &repo, &[V2], &["install", command, "--host", HOSTS]);
        let printed = String::from_utf8(printed.stdout).unwrap();
        let rerun = format!(
            "NOT APPLIED, rerun with --yes: blindhunk install {command} --host {HOSTS} --yes\n"
        );
        assert!(printed.ends_with(&rerun), "{printed}");
        assert_eq!(manifest(env.root.path()), before, "{command}");
        // What the preview announced is what `--yes` does.
        applied(&env, &repo, &[V2], command, PROJECT);
        for listed in report["actions"].as_array().unwrap() {
            let path = Path::new(text(listed, "path"));
            let digest = fs::read(path)
                .ok()
                .map(|bytes| blake3::hash(&bytes).to_hex().to_string());
            assert_eq!(
                listed["intended_digest"].as_str(),
                digest.as_deref(),
                "{command}: {listed}"
            );
        }
    }
}

#[test]
fn a_pending_file_that_was_edited_is_kept_and_the_transaction_ends() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    update_killed(&env, &repo, &files);
    edit(&files[1], "blindhunk_mcp = true", "blindhunk_mcp = false");
    let kept = read(&files[1]);
    let out = install(&env, &repo, &[], "repair", PROJECT, false);
    failed(out, "user_modified");
    let out = install(&env, &repo, &[], "repair", PROJECT, true);
    let (report, error) = failed(out, "user_modified");
    assert_eq!(action(&report, TOML)["user_modified"], true, "{report}");
    assert!(
        text(&error, "remedy").contains(&run_as("repair", PROJECT)),
        "{error}"
    );
    assert_eq!(read(&files[1]), kept);
    assert_eq!(
        journal(&env, "project"),
        ["install committed", "update aborted", "repair committed"]
    );
    // The way out: every other command works again, and deleting the blocks ends it.
    let out = install(&env, &repo, &[], "uninstall", AGENTS_ONLY, true);
    ok(out);
    put(&files[1], USER_TOML);
    applied(&env, &repo, &[], "repair", &["--host", "fixture-toml"]);
    assert!(string(&files[1]).contains("blindhunk_version = 1"));
}

#[test]
fn an_edited_separate_file_that_was_created_is_kept() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    killed(&env, &repo, &[(AFTER, "3")], "", PROJECT);
    put(&files[2], "{\"mine\": true}\n");
    let out = install(&env, &repo, &[], "repair", PROJECT, false);
    let (report, _) = failed(out, "user_modified");
    assert_eq!(action(&report, JSON)["user_modified"], true, "{report}");
    let out = install(&env, &repo, &[], "repair", PROJECT, true);
    let (_, error) = failed(out, "user_modified");
    assert!(text(&error, "remedy").contains("move each file"), "{error}");
    assert_eq!(string(&files[2]), "{\"mine\": true}\n");
    assert_eq!(string(&files[1]), USER_TOML);
    assert_eq!(
        journal(&env, "project"),
        ["install aborted", "repair committed"]
    );
    fs::rename(&files[2], repo.join("aside.json")).unwrap();
    applied(&env, &repo, &[], "", PROJECT);
}

#[test]
fn a_target_behind_a_link_that_leads_elsewhere_stays_pending_until_the_link_is_back() {
    for user in [false, true] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let root = if user { env.home.clone() } else { repo.clone() };
        for dir in ["real", "other"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let link = root.join(".fixturehost");
        symlink("real", &link).unwrap();
        let hosts: &[&str] = if user {
            USER
        } else {
            &["--host", "agents-md,fixture-json"]
        };
        applied(&env, &repo, &[], "", hosts);
        let v1 = string(&root.join("real/blindhunk.json"));
        // The separate file is the second one that is written.
        killed(&env, &repo, &[V2, (AFTER, "2")], "update", hosts);
        fs::remove_file(&link).unwrap();
        symlink("other", &link).unwrap();
        for yes in [false, true] {
            let out = install(&env, &repo, &[], "repair", hosts, yes);
            let (_, error) = failed(out, "io_error");
            assert!(
                text(&error, "message").contains("leads elsewhere"),
                "{error}"
            );
            let remedy = text(&error, "remedy");
            assert!(remedy.ends_with(&run_as("repair", hosts)), "{remedy}");
        }
        let scope = if user { "user" } else { "project" };
        assert!(journal(&env, scope).contains(&"update pending".to_owned()));
        // The file that could be put back is.
        if !user {
            assert!(!string(&repo.join(AGENTS)).contains("config explain"));
        }
        fs::remove_file(&link).unwrap();
        symlink("real", &link).unwrap();
        applied(&env, &repo, &[], "repair", hosts);
        assert_eq!(string(&root.join("real/blindhunk.json")), v1);
    }
}

/// A linked worktree of `repo` beside it.
fn worktree(env: &Env, repo: &Path) -> PathBuf {
    let other = repo.with_file_name("linked");
    git(
        env,
        repo,
        &["worktree", "add", "-q", other.to_str().unwrap()],
    );
    other
}

#[test]
fn each_worktree_of_a_shared_journal_is_acted_on_alone() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = worktree(&env, &repo);
    let at = |root: &Path| [AGENTS, TOML, JSON].map(|rel| root.join(rel));
    let original = state(&at(&repo));
    let original_other = state(&at(&other));
    applied(&env, &repo, &[], "", PROJECT);
    applied(&env, &other, &[], "", PROJECT);
    let second = state(&at(&other));
    applied(&env, &repo, &[V2], "update", PROJECT);
    let first = state(&at(&repo));
    assert_eq!(state(&at(&other)), second);
    // The newest install or update of `other` is its install.
    applied(&env, &other, &[V2], "rollback", PROJECT);
    assert_eq!(state(&at(&repo)), first);
    assert_eq!(state(&at(&other)), original_other);
    applied(&env, &other, &[], "", PROJECT);
    applied(&env, &repo, &[], "uninstall", PROJECT);
    assert_eq!(state(&at(&repo)), original);
    assert_eq!(state(&at(&other)), second);

    // A pending transaction of `other` is repaired there, from here.
    killed(&env, &other, &[V2, (AFTER, "2")], "update", PROJECT);
    let out = install(&env, &repo, &[], "update", PROJECT, true);
    let (_, error) = failed(out, "recovery_pending");
    assert!(
        text(&error, "message").contains(other.to_str().unwrap()),
        "{error}"
    );
    let report = applied(&env, &repo, &[], "repair", PROJECT);
    assert!(notes(&report).contains("is repaired there"), "{report}");
    assert_eq!(state(&at(&other)), second);
    assert_eq!(state(&at(&repo)), original);
}

#[test]
fn a_removed_worktree_only_ends_its_transaction() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = worktree(&env, &repo);
    applied(&env, &other, &[], "", PROJECT);
    killed(&env, &other, &[V2, (AFTER, "1")], "update", PROJECT);
    fs::remove_dir_all(&other).unwrap();
    let report = ok(install(&env, &repo, &[], "repair", &[], false));
    assert!(notes(&report).contains("is not there any more"), "{report}");
    assert!(
        notes(&report).contains("it is only marked aborted"),
        "{report}"
    );
    let report = applied(&env, &repo, &[], "repair", &[]);
    assert_eq!(report["aborted"].as_array().unwrap().len(), 1, "{report}");
    assert_eq!(
        journal(&env, "project"),
        ["install committed", "update aborted"]
    );
    applied(&env, &repo, &[], "", PROJECT);
}

#[test]
fn a_home_that_is_gone_only_ends_its_transaction() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    applied(&env, &repo, &[], "", USER);
    killed(&env, &repo, &[V2, (BEFORE, "2")], "update", USER);
    fs::remove_dir_all(&env.home).unwrap();
    let next = env.root.path().join("home2");
    fs::create_dir(&next).unwrap();
    let vars: Vars = &[("HOME", next.to_str().unwrap())];
    let report = ok(install(&env, &repo, vars, "repair", USER, false));
    assert!(notes(&report).contains("is not there any more"), "{report}");
    applied(&env, &repo, vars, "repair", USER);
    assert_eq!(
        journal(&env, "user"),
        ["install committed", "update aborted"]
    );
    assert_eq!(manifest(&next).len(), 0);
    applied(&env, &repo, vars, "", USER);
}

#[test]
fn a_broken_configuration_keeps_no_one_from_rollback_repair_or_uninstall() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = state(&files);
    let config = repo.join(".blindhunk.toml");
    let missing = ["--host", HOSTS, "--policy", "none.toml"];
    for broken in ["nope = 1\n", "schema_version = 1\n"] {
        applied(&env, &repo, &[], "", PROJECT);
        applied(&env, &repo, &[V2], "update", PROJECT);
        put(&config, broken);
        // `--policy` is not read by these three.
        applied(&env, &repo, &[V2], "rollback", &missing);
        applied(&env, &repo, &[V2], "repair", &missing);
        let report = applied(&env, &repo, &[V2], "uninstall", &missing);
        assert_eq!(report["repo_config"], "not read", "{report}");
        assert_eq!(state(&files), original);
        fs::remove_file(&config).unwrap();
    }
    applied(&env, &repo, &[], "", PROJECT);
    let installed = state(&files);
    let out = install(&env, &repo, &[V2], "update", &missing, true);
    let (_, error) = failed(out, "config_invalid");
    let way = format!("`blindhunk install update --host {HOSTS} --policy=none.toml`");
    assert!(text(&error, "remedy").contains(&way), "{error}");
    put(&config, "schema_version = 1\n[quality]\nx = 1\n");
    let out = install(&env, &repo, &[V2], "update", PROJECT, true);
    let (_, error) = failed(out, "config_invalid");
    assert!(
        text(&error, "remedy").contains(&run_as("update", PROJECT)),
        "{error}"
    );
    assert_eq!(state(&files), installed);
    // Unapproved, the file does not count.
    put(&config, "schema_version = 1\n");
    let report = applied(&env, &repo, &[V2], "update", PROJECT);
    assert_eq!(report["repo_config"], "untrusted (not applied)");
}

#[test]
fn an_older_version_that_blindhunk_wrote_is_updated_and_a_newer_one_is_left() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    applied(&env, &repo, &[], "", PROJECT);
    let v1 = files.each_ref().map(|f| read(f));
    applied(&env, &repo, &[V2], "update", PROJECT);
    let v2 = state(&files);
    // As a checkout of an older commit would bring them back.
    for (file, bytes) in files.iter().zip(&v1) {
        put(file, bytes);
    }
    // `uninstall` removes only what the journal records now.
    let out = install(&env, &repo, &[V2], "uninstall", PROJECT, false);
    let (report, _) = failed(out, "user_modified");
    for rel in [AGENTS, TOML, JSON] {
        assert_eq!(action(&report, rel)["user_modified"], true, "{report}");
    }
    applied(&env, &repo, &[V2], "update", PROJECT);
    assert_eq!(state(&files), v2);
    // This build writes version 1: nothing is lowered.
    let report = applied(&env, &repo, &[], "update", PROJECT);
    assert!(notes(&report).contains("upgrade blindhunk"), "{report}");
    assert_eq!(report["txn_id"], Value::Null);
    assert_eq!(state(&files), v2);
}

#[test]
fn a_change_that_would_break_the_file_is_refused_and_repair_keeps_the_file() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    // A key of the user's that the block of the adapter defines too.
    without_block(&files[1], "fixture-toml:core");
    let mut now = "blindhunk_mcp = false\n".to_owned();
    now.push_str(&string(&files[1]));
    put(&files[1], &now);
    let before = state(&files);
    let out = install(&env, &repo, &[], "repair", PROJECT, true);
    let (report, _) = failed(out, "user_modified");
    let note = action(&report, TOML)["note"].as_str().unwrap();
    assert!(note.contains("blindhunk_mcp"), "{report}");
    assert_eq!(state(&files), before);
    // `update` writes nothing at all.
    let fixed = string(&files[1]).replace("blindhunk_mcp = false\n", "");
    put(&files[1], &fixed);
    applied(&env, &repo, &[], "repair", PROJECT);
    let mut now = "blindhunk_version = 9\n".to_owned();
    now.push_str(&string(&files[1]));
    put(&files[1], &now);
    let before = state(&files);
    let out = install(&env, &repo, &[V2], "update", PROJECT, true);
    let (_, error) = failed(out, "config_invalid");
    assert!(
        text(&error, "remedy").contains(&run_as("update", PROJECT)),
        "{error}"
    );
    assert_eq!(state(&files), before);
}

/// Makes the second block of `toml` one that no version of the adapter has any more; gives the
/// files of then and the text of that block with the blank line before it.
fn drop_a_block(env: &Env, toml: &Path) -> (Vec<Option<(String, u32)>>, String) {
    edit(
        toml,
        ">>> blindhunk:fixture-toml:hooks ",
        ">>> blindhunk:fixture-toml:old ",
    );
    edit(
        toml,
        "<<< blindhunk:fixture-toml:hooks ",
        "<<< blindhunk:fixture-toml:old ",
    );
    let conn = Connection::open(&databases(env)[0]).unwrap();
    let region: Vec<u8> = conn
        .query_row(
            "SELECT new_region FROM files WHERE block = 'hooks'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let region = String::from_utf8(region).unwrap();
    let region = region.replace("fixture-toml:hooks ", "fixture-toml:old ");
    conn.execute(
        "UPDATE files SET block = 'old', new_region = ?1 WHERE block = 'hooks'",
        [region.into_bytes()],
    )
    .unwrap();
    drop(conn);
    let text = string(toml);
    let at = text.find("\n# >>> blindhunk:fixture-toml:old ").unwrap();
    let repo = toml.parent().unwrap().parent().unwrap();
    let files = [AGENTS, TOML, JSON].map(|rel| repo.join(rel));
    (state(&files), text[at..].to_owned())
}

/// A version that drops a block and adds one: the journal and the file name a `hooks` block that
/// the target does not have.
#[test]
fn update_removes_a_dropped_block_and_inserts_a_new_one() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    let new = state(&files);
    drop_a_block(&env, &files[1]);
    let old = state(&files);
    applied(&env, &repo, &[], "update", PROJECT);
    assert_eq!(state(&files), new);
    applied(&env, &repo, &[], "rollback", PROJECT);
    assert_eq!(state(&files), old);
    applied(&env, &repo, &[], "uninstall", PROJECT);
    assert_eq!(string(&files[1]), USER_TOML);
}

/// The update dropped a block and the user wrote another one in its place: it is neither what
/// the journal records nor what the rollback brings back.
#[test]
fn a_dropped_block_that_is_there_again_edited_is_kept_by_rollback() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    let (old, block) = drop_a_block(&env, &files[1]);
    applied(&env, &repo, &[], "update", PROJECT);
    let new = read(&files[1]);
    let edited = block.replace("post_tool", "mine_tool");
    put(&files[1], [&new[..], edited.as_bytes()].concat());
    let held = state(&files);
    let out = install(&env, &repo, &[], "rollback", PROJECT, true);
    let (report, _) = failed(out, "user_modified");
    assert_eq!(action(&report, TOML)["user_modified"], true, "{report}");
    assert_eq!(state(&files)[1], held[1]);
    // Restored, it is taken over, and `uninstall` removes it.
    put(&files[1], [&new[..], block.as_bytes()].concat());
    applied(&env, &repo, &[], "rollback", &["--host", "fixture-toml"]);
    assert_eq!(state(&files)[1], old[1]);
    applied(&env, &repo, &[], "uninstall", PROJECT);
    assert_eq!(string(&files[1]), USER_TOML);
}

#[test]
fn a_project_that_is_home_keeps_what_the_other_scope_records() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let home: Vars = &[("HOME", repo.to_str().unwrap())];
    let hosts: &[&str] = &["--host", "fixture-toml,fixture-json"];
    let user = [hosts, &["--scope", "user"]].concat();
    let files = [repo.join(TOML), repo.join(JSON)];
    applied(&env, &repo, home, "", hosts);
    let report = applied(&env, &repo, home, "uninstall", &user);
    assert_eq!(report["txn_id"], Value::Null, "{report}");
    // Both journals come to record the same files.
    for file in &files {
        fs::remove_file(file).unwrap();
    }
    applied(&env, &repo, home, "", &user);
    let both = state(&files);
    let report = applied(&env, &repo, home, "uninstall", &user);
    assert!(
        notes(&report).contains("the project scope records"),
        "{report}"
    );
    assert_eq!(state(&files), both);
    applied(&env, &repo, home, "uninstall", hosts);
    assert!(files.iter().all(|f| !f.exists()), "{:?}", state(&files));
}

#[test]
fn what_a_root_with_control_characters_says_cannot_forge_lines() {
    let env = Env::new();
    let mixed = doctor_mixed(&env);
    let repo = mixed.with_file_name("evil\nnote: forged");
    fs::rename(&mixed, &repo).unwrap();
    applied(&env, &repo, &[], "", AGENTS_ONLY);
    fs::remove_file(repo.join(AGENTS)).unwrap();
    let out = call(&env, &repo, &[], &["install", "uninstall"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let out = String::from_utf8(out.stdout).unwrap();
    assert!(out.contains("evil\\u{a}note: forged"), "{out}");
    assert!(!out.contains("\nnote: forged"), "{out}");
}

/// The remedy of a failure of `command`, which must name it.
fn names(env: &Env, repo: &Path, command: &str, hosts: &[&str], code: &str) {
    let out = install(env, repo, &[V2], command, hosts, true);
    let (_, error) = failed(out, code);
    assert!(
        text(&error, "remedy").contains(&run_as(command, hosts)),
        "{command}, {code}: {error}"
    );
}

#[test]
fn every_refusal_names_the_command_that_failed() {
    for command in ["update", "rollback", "repair", "uninstall"] {
        for hosts in [PROJECT, USER] {
            let env = Env::new();
            let repo = doctor_mixed(&env);
            let user = hosts == USER;
            let files = if user {
                [env.home.join(TOML), env.home.join(JSON)]
            } else {
                [repo.join(AGENTS), repo.join(TOML)]
            };
            applied(&env, &repo, &[], "", hosts);
            if command == "rollback" {
                applied(&env, &repo, &[V2], "update", hosts);
            }
            // The plan cannot be written.
            let mut cmd = command_of(&env, &repo, command, hosts);
            cmd.stdout(Stdio::from(fs::File::open(&files[0]).unwrap()));
            let out = cmd.output().unwrap();
            let (_, error) = failed(out, "io_error");
            assert!(
                text(&error, "remedy").contains(&run_as(command, hosts)),
                "{error}"
            );
            let db = databases(&env).remove(0);
            let dir = db.parent().unwrap().to_owned();
            let log = db.with_file_name("setup.sqlite-wal");
            let aside = env.root.path().join("aside");
            // A log beside no database.
            fs::rename(&db, &aside).unwrap();
            put(&log, "kept");
            names(&env, &repo, command, hosts, "store_error");
            fs::remove_file(&log).unwrap();
            // A link that leads nowhere.
            symlink("nowhere", &db).unwrap();
            names(&env, &repo, command, hosts, "store_error");
            fs::remove_file(&db).unwrap();
            fs::rename(&aside, &db).unwrap();
            // A store directory that cannot be examined.
            chmod(&dir, 0o000);
            if db.symlink_metadata().is_err() {
                names(&env, &repo, command, hosts, "store_error");
            } else {
                let _ = writeln!(
                    std::io::stderr(),
                    "NOT-RUN: mode 0000 is searchable (root?)"
                );
            }
            chmod(&dir, 0o700);
            // A target that cannot be written: a repair writes only when something is to do.
            let written = if user { &files[0] } else { &files[1] };
            if command == "repair" {
                fs::remove_file(&files[0]).unwrap();
                if !user {
                    put(written, USER_TOML);
                } else {
                    fs::remove_file(&files[1]).unwrap();
                    put(written, USER_TOML);
                }
            }
            chmod(written, 0o444);
            names(&env, &repo, command, hosts, "io_error");
        }
    }
}

fn command_of(env: &Env, repo: &Path, action: &str, hosts: &[&str]) -> std::process::Command {
    let args = [&["install", action, "--yes", "--json"][..], hosts].concat();
    let mut cmd = command(env, repo, &args);
    cmd.env(V2.0, V2.1).stderr(Stdio::piped());
    cmd
}

const LOOK: &str = "BLINDHUNK_TEST_INSTALL_SECOND_LOOK";

fn digest(path: &Path) -> Value {
    match fs::read(path) {
        Ok(bytes) => json!(blake3::hash(&bytes).to_hex().to_string()),
        Err(_) => Value::Null,
    }
}

/// The failing or hinted command as a remedy names it.
fn run_as(action: &str, hosts: &[&str]) -> String {
    let space = if action.is_empty() { "" } else { " " };
    format!(
        "`blindhunk install{space}{action} {}`",
        hosts.join(" ").trim()
    )
}

/// A second repository, or with `git` false a plain directory.
fn elsewhere(env: &Env, name: &str, init: bool) -> PathBuf {
    let path = env.root.path().canonicalize().unwrap().join(name);
    fs::create_dir(&path).unwrap();
    if init {
        git(env, &path, &["init", "-q"]);
    }
    path
}

#[test]
fn a_repair_over_two_roots_that_is_killed_is_repeated_from_either_checkout() {
    for ends in ["repo", "linked", "gone"] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let other = worktree(&env, &repo);
        let at = |root: &Path| [AGENTS, TOML, JSON].map(|rel| root.join(rel));
        applied(&env, &repo, &[], "", PROJECT);
        applied(&env, &other, &[], "", PROJECT);
        let (first, second) = (state(&at(&repo)), state(&at(&other)));
        killed(&env, &other, &[V2, (AFTER, "1")], "update", PROJECT);
        fs::remove_file(other.join(AGENTS)).unwrap();
        fs::remove_file(repo.join(JSON)).unwrap();
        killed(&env, &repo, &[(AFTER, "1")], "repair", PROJECT);
        // It holds rows of both roots, so each repairs it without going anywhere.
        for cwd in [&repo, &other] {
            let out = install(&env, cwd, &[], "uninstall", PROJECT, true);
            let (_, error) = failed(out, "recovery_pending");
            assert!(
                !text(&error, "message").contains(" in `"),
                "{ends}: {error}"
            );
            assert!(!text(&error, "remedy").contains("cd "), "{ends}: {error}");
        }
        let cwd = if ends == "linked" { &other } else { &repo };
        if ends == "gone" {
            fs::remove_dir_all(&other).unwrap();
        }
        applied(&env, cwd, &[], "repair", PROJECT);
        let journaled = journal(&env, "project");
        assert!(
            journaled.iter().all(|txn| !txn.ends_with(" pending")),
            "{ends}: {journaled:?}"
        );
        assert_eq!(temps(&repo), Vec::<PathBuf>::new(), "{ends}");
        applied(&env, &repo, &[], "repair", PROJECT);
        assert_eq!(state(&at(&repo)), first, "{ends}");
        if ends != "gone" {
            // The user's lines went with the deleted file; its block is back.
            assert_eq!(state(&at(&other))[1..], second[1..], "{ends}");
            let agents = string(&other.join(AGENTS));
            assert!(
                agents.starts_with("<!-- >>> blindhunk:agents-md:main v1 "),
                "{ends}"
            );
            assert_eq!(temps(&other), Vec::<PathBuf>::new(), "{ends}");
        }
    }
}

#[test]
fn the_project_that_is_home_is_looked_at_from_any_directory() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = elsewhere(&env, "second", true);
    let home: Vars = &[("HOME", repo.to_str().unwrap())];
    let hosts: &[&str] = &["--host", "fixture-json"];
    let user: &[&str] = &["--host", "fixture-json", "--scope", "user"];
    let json = repo.join(JSON);
    applied(&env, &repo, home, "", hosts);
    fs::remove_file(&json).unwrap();
    applied(&env, &repo, home, "", user);
    let recorded = read(&json);

    killed(&env, &repo, &[home[0], V2, (AFTER, "1")], "update", hosts);
    for yes in [false, true] {
        let out = install(&env, &other, home, "uninstall", user, yes);
        let (_, error) = failed(out, "recovery_pending");
        assert!(
            text(&error, "message").contains(&format!("in `{}`", repo.display())),
            "{error}"
        );
        assert!(
            text(&error, "remedy").ends_with(&format!("then rerun {}", run_as("uninstall", user))),
            "{error}"
        );
    }
    applied(&env, &repo, home, "repair", hosts);
    let report = applied(&env, &other, home, "uninstall", user);
    assert!(
        notes(&report).contains("the project scope records"),
        "{report}"
    );
    assert_eq!(read(&json), recorded);
}

#[test]
fn a_home_whose_project_cannot_be_told_is_refused_before_a_write() {
    let env = Env::new();
    let other = elsewhere(&env, "second", true);
    let plain = elsewhere(&env, "plain", false);
    let user: &[&str] = &["--host", "fixture-json", "--scope", "user"];
    put(&env.home.join(".git"), "gitdir: /nonexistent/blindhunk\n");
    let before = manifest(&env.home);
    for yes in [false, true] {
        let out = install(&env, &other, &[], "uninstall", user, yes);
        let (_, error) = failed(out, "git_failed");
        let message = text(&error, "message");
        assert!(message.contains("records these files too"), "{error}");
        assert!(message.contains(env.home.to_str().unwrap()), "{error}");
        assert!(
            text(&error, "remedy").contains(&run_as("uninstall", user)),
            "{error}"
        );
        assert_eq!(manifest(&env.home), before);
        assert_eq!(journal(&env, "user"), Vec::<String>::new());
    }
    fs::rename(env.bin.join("git"), env.bin.join("git-aside")).unwrap();
    fs::remove_file(env.home.join(".git")).unwrap();
    fs::create_dir(env.home.join(".git")).unwrap();
    put(&env.home.join(".git/HEAD"), "ref: refs/heads/main\n");
    let out = install(&env, &plain, &[], "uninstall", user, true);
    let (_, error) = failed(out, "git_failed");
    assert!(text(&error, "message").contains("no usable git"), "{error}");
    // A home that is no repository needs no git.
    fs::remove_dir_all(env.home.join(".git")).unwrap();
    applied(&env, &plain, &[], "uninstall", user);
}

#[test]
fn a_partly_kept_rollback_ends_as_its_remedy_says() {
    for update in [false, true] {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        let original = state(&files);
        applied(&env, &repo, &[], "", PROJECT);
        let v1 = state(&files);
        let vars: Vars = if update { &[V2] } else { &[] };
        if update {
            applied(&env, &repo, vars, "update", PROJECT);
        }
        let installed = read(&files[1]);
        edit(&files[1], "blindhunk_mcp = true", "blindhunk_mcp = false");
        let out = install(&env, &repo, vars, "rollback", PROJECT, true);
        let (_, error) = failed(out, "user_modified");
        let remedy = text(&error, "remedy");
        assert!(remedy.contains("restore each kept block"), "{error}");
        assert!(!remedy.contains("delete the whole block"), "{error}");
        let way = run_as("rollback", &["--host", "fixture-toml"]);
        assert!(remedy.ends_with(&format!("then rerun {way}")), "{error}");
        put(&files[1], installed);
        applied(&env, &repo, vars, "rollback", &["--host", "fixture-toml"]);
        assert_eq!(
            state(&files),
            if update { v1 } else { original },
            "{update}"
        );
    }
}

#[test]
fn each_host_is_rolled_back_alone() {
    let others = run_as("rollback", &["--host", "fixture-toml,fixture-json"]);
    for first in ["rollback", "uninstall"] {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        installed(&env, &repo, &files);
        let v1 = state(&files);
        applied(&env, &repo, &[V2], "update", PROJECT);
        let v2 = state(&files);
        applied(&env, &repo, &[V2], first, AGENTS_ONLY);
        for hosts in [AGENTS_ONLY, &[]] {
            let out = install(&env, &repo, &[V2], "rollback", hosts, true);
            let (_, error) = failed(out, "rollback_unavailable");
            assert!(text(&error, "remedy").contains(&others), "{first}: {error}");
        }
        applied(&env, &repo, &[V2], "rollback", &["--host", "fixture-toml"]);
        assert_eq!(state(&files)[1], v1[1], "{first}");
        assert_eq!(state(&files)[2], v2[2], "{first}");
        applied(&env, &repo, &[V2], "rollback", &["--host", "fixture-json"]);
        assert_eq!(state(&files)[1..], v1[1..], "{first}");
    }
    // Without `--host` a host that was uninstalled counts too: `--host` still rolls back the
    // others.
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    let v1 = state(&files);
    applied(&env, &repo, &[V2], "update", PROJECT);
    applied(&env, &repo, &[V2], "uninstall", &["--host", "fixture-json"]);
    let held = state(&files);
    let out = install(&env, &repo, &[V2], "rollback", &[], true);
    let (_, error) = failed(out, "rollback_unavailable");
    let kept: &[&str] = &["--host", "agents-md,fixture-toml"];
    let way = run_as("rollback", kept);
    assert!(text(&error, "remedy").contains(&way), "{error}");
    assert_eq!(state(&files), held);
    applied(&env, &repo, &[V2], "rollback", kept);
    assert_eq!(state(&files)[..2], v1[..2]);
}

/// Two installs one after the other: a second plain `rollback` reverts nothing more (AC-022).
#[test]
fn a_second_plain_rollback_is_refused_after_two_installs() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = state(&files);
    applied(&env, &repo, &[], "", AGENTS_ONLY);
    applied(&env, &repo, &[], "", &["--host", "fixture-toml"]);
    applied(&env, &repo, &[], "rollback", &[]);
    let (held, kinds) = (state(&files), journal(&env, "project"));
    let out = install(&env, &repo, &[], "rollback", &[], true);
    let (_, error) = failed(out, "rollback_unavailable");
    let way = run_as("rollback", AGENTS_ONLY);
    assert!(text(&error, "remedy").contains(&way), "{error}");
    assert_eq!(state(&files), held);
    assert_eq!(journal(&env, "project"), kinds);
    applied(&env, &repo, &[], "rollback", AGENTS_ONLY);
    assert_eq!(state(&files), original);
}

/// The files as an update to version 2 leaves them.
fn version_two(prepare: fn(&Env, &Path, &[PathBuf; 3])) -> [String; 3] {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    prepare(&env, &repo, &files);
    applied(&env, &repo, &[V2], "update", PROJECT);
    files.each_ref().map(|f| string(f))
}

#[test]
fn text_that_this_build_already_writes_is_taken_over_without_a_write() {
    // Whether the files are ones that `install` creates.
    for (prepare, new) in [
        (installed as fn(&Env, &Path, &[PathBuf; 3]), false),
        (created, true),
    ] {
        let pulled = version_two(prepare);
        let env = Env::new();
        let (repo, files) = mixed(&env);
        if new {
            fs::remove_file(&files[0]).unwrap();
            fs::remove_file(&files[1]).unwrap();
        }
        let original = state(&files);
        applied(&env, &repo, &[], "", PROJECT);
        for (file, bytes) in files.iter().zip(&pulled) {
            put(file, bytes);
        }
        let held = state(&files);
        let stamps = || {
            files.each_ref().map(|f| {
                let meta = fs::metadata(f).unwrap();
                (meta.mtime(), meta.mtime_nsec(), meta.ino())
            })
        };
        let before = stamps();
        let out = install(&env, &repo, &[V2], "uninstall", PROJECT, false);
        let (_, error) = failed(out, "user_modified");
        assert!(
            text(&error, "remedy").contains(&run_as("update", PROJECT)),
            "{error}"
        );
        let report = applied(&env, &repo, &[V2], "repair", PROJECT);
        assert_eq!(report["txn_id"], Value::Null, "{report}");
        let out = install(&env, &repo, &[V2], "rollback", PROJECT, true);
        failed(out, "user_modified");
        let report = applied(&env, &repo, &[V2], "update", PROJECT);
        assert!(report["txn_id"].is_string(), "{report}");
        let actions = report["actions"].as_array().unwrap();
        assert!(actions.iter().all(|a| a["action"] == "none"), "{report}");
        assert_eq!(state(&files), held);
        assert_eq!(stamps(), before);
        // The journal holds what the files hold, and nothing of it is written back.
        for command in ["update", "rollback", "repair"] {
            let report = applied(&env, &repo, &[V2], command, PROJECT);
            assert_eq!(report["txn_id"], Value::Null, "{command}: {report}");
            assert_eq!(state(&files), held, "{command}");
        }
        applied(&env, &repo, &[V2], "uninstall", PROJECT);
        assert_eq!(state(&files), original);
    }
}

#[test]
fn a_rollback_takes_over_files_that_are_already_back() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = state(&files);
    installed(&env, &repo, &files);
    let v1 = files.each_ref().map(|f| read(f));
    applied(&env, &repo, &[V2], "update", PROJECT);
    for (file, bytes) in files.iter().zip(&v1) {
        put(file, bytes);
    }
    let held = state(&files);
    let report = applied(&env, &repo, &[V2], "rollback", PROJECT);
    assert!(report["txn_id"].is_string(), "{report}");
    assert_eq!(state(&files), held);
    applied(&env, &repo, &[V2], "uninstall", PROJECT);
    assert_eq!(state(&files), original);
}

#[test]
fn the_preview_after_a_killed_repair_says_what_yes_does() {
    for n in ["1", "2"] {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        installed(&env, &repo, &files);
        fs::remove_file(&files[0]).unwrap();
        fs::remove_file(&files[2]).unwrap();
        killed(&env, &repo, &[(AFTER, n)], "repair", PROJECT);
        let preview = ok(install(&env, &repo, &[], "repair", PROJECT, false));
        let report = applied(&env, &repo, &[], "repair", PROJECT);
        for (file, rel) in [(&files[0], AGENTS), (&files[2], JSON)] {
            for told in [&preview, &report] {
                let listed = action(told, rel);
                assert_eq!(listed["intended_digest"], digest(file), "{n}: {told}");
                assert_ne!(listed["action"], "delete", "{n}: {told}");
            }
        }
    }
}

#[test]
fn a_partly_successful_repair_says_what_it_did() {
    let broken = |env: &Env| {
        let (repo, files) = mixed(env);
        installed(env, &repo, &files);
        fs::remove_file(&files[0]).unwrap();
        put(&repo.join("elsewhere"), "x");
        symlink("elsewhere", &files[0]).unwrap();
        (repo, files)
    };
    let env = Env::new();
    let (repo, files) = broken(&env);
    fs::remove_file(&files[2]).unwrap();
    let args = ["install", "repair", "--host", HOSTS, "--yes"];
    let out = call(&env, &repo, &[], &args);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(said.contains("APPLIED as transaction"), "{said}");
    assert!(files[2].exists());

    let env = Env::new();
    let (repo, files) = broken(&env);
    edit(&files[1], "blindhunk_mcp = true", "blindhunk_mcp = false");
    let out = install(&env, &repo, &[], "repair", PROJECT, true);
    let (report, _) = failed(out, "unsafe_path");
    assert!(!notes(&report).contains("nothing to repair"), "{report}");
}

#[test]
fn the_hints_of_a_user_scope_run_carry_its_flags() {
    let remedy_of = |out: Output, code: &str| {
        let (_, error) = failed(out, code);
        text(&error, "remedy").to_owned()
    };
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let one: &[&str] = &["--host", "fixture-toml", "--scope", "user"];
    let report = applied(&env, &repo, &[], "uninstall", one);
    assert!(notes(&report).contains("--host fixture-toml"), "{report}");
    assert!(notes(&report).contains("--scope user"), "{report}");

    let report = applied(&env, &repo, &[], "rollback", USER);
    let way = format!("{} installs it", run_as("", USER));
    assert!(notes(&report).contains(&way), "{report}");
    applied(&env, &repo, &[], "", USER);
    let report = ok(install(&env, &repo, &[V2], "", USER, false));
    assert!(notes(&report).contains(&run_as("update", USER)), "{report}");
    fs::remove_file(env.home.join(JSON)).unwrap();
    let report = ok(install(&env, &repo, &[], "uninstall", USER, false));
    assert!(notes(&report).contains(&run_as("repair", USER)), "{report}");
    applied(&env, &repo, &[], "repair", USER);
    edit(
        &env.home.join(TOML),
        "blindhunk_mcp = true",
        "blindhunk_mcp = false",
    );
    let out = install(&env, &repo, &[], "uninstall", USER, true);
    let remedy = remedy_of(out, "user_modified");
    assert!(
        remedy.ends_with(&format!("then rerun {}", run_as("uninstall", USER))),
        "{remedy}"
    );
    edit(
        &env.home.join(TOML),
        "blindhunk_mcp = false",
        "blindhunk_mcp = true",
    );
    applied(&env, &repo, &[], "", USER);

    // A block that the journal has no row of.
    let user = databases(&env)
        .into_iter()
        .find(|db| db.parent().unwrap().ends_with("user"))
        .unwrap();
    let conn = Connection::open(&user).unwrap();
    conn.execute("DELETE FROM files WHERE block = 'core'", [])
        .unwrap();
    drop(conn);
    let report = ok(install(&env, &repo, &[V2], "update", USER, false));
    assert!(notes(&report).contains(&run_as("update", USER)), "{report}");

    killed(&env, &repo, &[V2, (BEFORE, "1")], "update", USER);
    for command in ["", "uninstall"] {
        let out = install(&env, &repo, &[], command, USER, true);
        let remedy = remedy_of(out, "recovery_pending");
        assert!(
            remedy.ends_with(&format!("then rerun {}", run_as(command, USER))),
            "{remedy}"
        );
    }
    // A pending file that cannot be looked at.
    let (json, aside) = (env.home.join(JSON), env.root.path().join("aside"));
    fs::rename(&json, &aside).unwrap();
    fs::create_dir(&json).unwrap();
    let out = install(&env, &repo, &[], "repair", USER, true);
    let (_, error) = failed(out, "unsafe_path");
    let remedy = text(&error, "remedy");
    let way = format!("then rerun {}", run_as("repair", USER));
    assert!(remedy.starts_with("make each path"), "{error}");
    assert!(remedy.ends_with(&way), "{error}");
    fs::remove_dir(&json).unwrap();
    fs::rename(&aside, &json).unwrap();
    let conn = Connection::open(&user).unwrap();
    conn.execute("UPDATE files SET adapter = 'gone-host'", [])
        .unwrap();
    drop(conn);
    let out = install(&env, &repo, &[], "repair", USER, true);
    let remedy = remedy_of(out, "adapter_unsupported");
    assert!(
        remedy.ends_with("then rerun `blindhunk install repair --scope user`"),
        "{remedy}"
    );
}

#[test]
fn a_directory_that_moved_above_a_pending_file_is_named_and_put_back() {
    for plain_file in [false, true] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let hosts: &[&str] = &["--host", "fixture-json"];
        let dir = repo.join(".fixturehost");
        let moved = repo.join("dot/fh");
        killed(&env, &repo, &[(AFTER, "1")], "", hosts);
        fs::create_dir(repo.join("dot")).unwrap();
        fs::rename(&dir, &moved).unwrap();
        if plain_file {
            put(&dir, "x");
        } else {
            symlink("dot/fh", &dir).unwrap();
        }
        for yes in [false, true] {
            let out = install(&env, &repo, &[], "repair", hosts, yes);
            assert_eq!(out.status.code(), Some(3), "{out:?}");
            let body = error_object(&out.stderr);
            let message = text(&body["error"], "message");
            assert!(message.contains(dir.to_str().unwrap()), "{body}");
            let now = if plain_file {
                "is a file"
            } else {
                moved.to_str().unwrap()
            };
            assert!(message.contains(now), "{body}");
            assert!(message.contains("put the directory back"), "{body}");
            let remedy = text(&body["error"], "remedy");
            assert!(!remedy.contains("a plain file inside"), "{body}");
            assert!(remedy.ends_with(&run_as("repair", hosts)), "{body}");
        }
        fs::remove_file(&dir).unwrap();
        fs::rename(&moved, &dir).unwrap();
        applied(&env, &repo, &[], "repair", hosts);
        assert_eq!(journal(&env, "project")[0], "install aborted");
        assert!(!repo.join(JSON).exists(), "{plain_file}");
        assert_eq!(temps(&repo), Vec::<PathBuf>::new());
    }
}

#[test]
fn a_directory_below_which_nothing_is_installed_any_more_is_the_users() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let hosts: &[&str] = &["--host", "fixture-json"];
    let dir = repo.join(".fixturehost");
    applied(&env, &repo, &[], "", hosts);
    applied(&env, &repo, &[], "uninstall", hosts);
    assert!(!dir.exists());
    fs::create_dir(&dir).unwrap();
    chmod(&dir, 0o700);
    applied(&env, &repo, &[], "", hosts);
    applied(&env, &repo, &[], "uninstall", hosts);
    assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o7777, 0o700);
}

#[test]
fn a_directory_that_is_a_link_now_or_cannot_be_removed_fails_no_uninstall() {
    for locked in [false, true] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let hosts: &[&str] = &["--host", "fixture-json"];
        let dir = repo.join(".fixturehost");
        applied(&env, &repo, &[], "", hosts);
        if locked {
            chmod(&repo, 0o555);
            if fs::write(repo.join("probe"), "").is_ok() {
                chmod(&repo, 0o755);
                let _ = writeln!(std::io::stderr(), "NOT-RUN: mode 0555 is writable (root?)");
                continue;
            }
        } else {
            fs::create_dir(repo.join("dot")).unwrap();
            fs::rename(&dir, repo.join("dot/fh")).unwrap();
            symlink("dot/fh", &dir).unwrap();
        }
        let out = install(&env, &repo, &[], "uninstall", hosts, true);
        if locked {
            chmod(&repo, 0o755);
        }
        let report = ok(out);
        assert!(report["txn_id"].is_string(), "{report}");
        assert_eq!(
            notes(&report).contains("was not removed"),
            locked,
            "{report}"
        );
        assert!(!repo.join(JSON).exists());
        assert!(dir.symlink_metadata().is_ok());
    }
}

#[test]
fn a_directory_row_that_leaves_the_root_removes_nothing() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let victim = repo.with_file_name("victim");
    fs::create_dir(&victim).unwrap();
    killed(
        &env,
        &repo,
        &[(AFTER, "1")],
        "",
        &["--host", "fixture-json"],
    );
    let forged = repo.join("../victim");
    let conn = Connection::open(&databases(&env)[0]).unwrap();
    let changed = conn
        .execute(
            "UPDATE files SET path = ?1 WHERE block = '/'",
            [forged.to_str().unwrap()],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(conn);
    let out = install(&env, &repo, &[], "repair", &[], true);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(victim.is_dir());
}

#[test]
fn a_cut_record_that_is_out_of_range_is_an_edit_and_no_panic() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    killed(&env, &repo, &[(AFTER, "1")], "uninstall", AGENTS_ONLY);
    let held = read(&files[0]);
    let conn = Connection::open(&databases(&env)[0]).unwrap();
    let changed = conn
        .execute(
            "UPDATE files SET prev_region = CAST('18446744073709551615 1' AS BLOB) WHERE block = '@'",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(conn);
    // Untouched by the user, so that the cut record counts.
    let out = install(&env, &repo, &[], "repair", AGENTS_ONLY, false);
    failed(out, "user_modified");
    assert_eq!(read(&files[0]), held);
}

#[test]
fn the_other_journal_is_looked_at_again_under_yes() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let home: Vars = &[("HOME", repo.to_str().unwrap())];
    let hosts: &[&str] = &["--host", "fixture-json"];
    let user: &[&str] = &["--host", "fixture-json", "--scope", "user"];
    applied(&env, &repo, home, "", hosts);
    let project = databases(&env).remove(0);
    assert!(!project.parent().unwrap().ends_with("user"));
    // As while another command changes the project store.
    let log = project.with_file_name("setup.sqlite-wal");
    fs::write(&log, "").unwrap();
    let seen = env.root.path().join("second-look");
    let args = [&["install", "uninstall", "--yes", "--json"][..], user].concat();
    let mut cmd = command(&env, &repo, &args);
    cmd.envs(home.iter().copied())
        .env(LOOK, &seen)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let start = std::time::Instant::now();
    while !seen.exists() {
        if child.try_wait().unwrap().is_some() {
            panic!("no second look: {:?}", child.wait_with_output().unwrap());
        }
        assert!(start.elapsed().as_secs() < 60, "no second look");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    fs::remove_file(&log).unwrap();
    fs::remove_file(&seen).unwrap();
    ok(child.wait_with_output().unwrap());
}

#[test]
fn a_pending_target_that_the_guard_refuses_is_not_shown_as_absent() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    killed(&env, &repo, &[V2, (AFTER, "1")], "update", AGENTS_ONLY);
    chmod(&files[0], 0o444);
    let args = ["install", "repair", "--host", "agents-md"];
    let out = call(&env, &repo, &[], &args);
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(said.contains(AGENTS), "{said}");
    assert!(!said.contains("current: absent"), "{said}");
}

#[test]
fn a_file_that_was_written_after_a_killed_uninstall_of_created_files_is_kept() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    created(&env, &repo, &files);
    killed(&env, &repo, &[(AFTER, "3")], "uninstall", PROJECT);
    assert!(!files[1].exists());
    put(&files[1], "mine = true\n");
    for yes in [false, true] {
        let out = install(&env, &repo, &[], "repair", PROJECT, yes);
        let (report, _) = failed(out, "user_modified");
        assert_eq!(action(&report, TOML)["user_modified"], true, "{report}");
        assert_eq!(string(&files[1]), "mine = true\n");
    }
}

#[test]
fn a_repair_is_not_what_rollback_reverts() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = state(&files);
    installed(&env, &repo, &files);
    fs::remove_file(&files[2]).unwrap();
    applied(&env, &repo, &[], "repair", PROJECT);
    applied(&env, &repo, &[], "rollback", PROJECT);
    assert_eq!(state(&files), original);

    installed(&env, &repo, &files);
    applied(&env, &repo, &[], "uninstall", PROJECT);
    // Something for a repair to do after the uninstall: a killed install.
    killed(&env, &repo, &[(BEFORE, "1")], "", PROJECT);
    applied(&env, &repo, &[], "repair", PROJECT);
    let out = install(&env, &repo, &[], "rollback", PROJECT, true);
    failed(out, "rollback_unavailable");
}

#[test]
fn an_update_with_nothing_to_do_writes_no_transaction() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let report = applied(&env, &repo, &[], "update", PROJECT);
    assert_eq!(report["txn_id"], Value::Null, "{report}");
    assert_eq!(journal(&env, "project"), Vec::<String>::new());
    installed(&env, &repo, &files);
    let report = applied(&env, &repo, &[], "update", PROJECT);
    assert_eq!(report["txn_id"], Value::Null, "{report}");
    assert_eq!(journal(&env, "project"), ["install committed"]);
}

#[test]
fn after_a_rollback_the_older_build_finds_its_own_version() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    let v1 = state(&files);
    applied(&env, &repo, &[V2], "update", PROJECT);
    applied(&env, &repo, &[V2], "rollback", PROJECT);
    let report = applied(&env, &repo, &[], "update", PROJECT);
    assert!(!notes(&report).contains("upgrade blindhunk"), "{report}");
    assert_eq!(report["txn_id"], Value::Null, "{report}");
    assert_eq!(state(&files), v1);
}

#[test]
fn rows_of_an_adapter_that_this_build_lacks_are_named_and_left() {
    let forget = |env: &Env| {
        let conn = Connection::open(&databases(env)[0]).unwrap();
        conn.execute(
            "UPDATE files SET adapter = 'gone-host' WHERE adapter = 'fixture-json'",
            [],
        )
        .unwrap();
    };
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    let held = read(&files[2]);
    forget(&env);
    let report = applied(&env, &repo, &[], "uninstall", &[]);
    let said = notes(&report);
    assert!(said.contains("gone-host"), "{report}");
    assert!(said.contains("upgrade blindhunk"), "{report}");
    assert_eq!(read(&files[2]), held);

    let env = Env::new();
    let (repo, files) = mixed(&env);
    update_killed(&env, &repo, &files);
    forget(&env);
    let out = install(&env, &repo, &[], "repair", &[], true);
    let (_, error) = failed(out, "adapter_unsupported");
    assert!(text(&error, "message").contains("gone-host"), "{error}");
    assert!(journal(&env, "project").contains(&"update pending".to_owned()));
}

#[test]
fn each_scope_of_a_project_that_is_home_minds_the_other() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let home: Vars = &[("HOME", repo.to_str().unwrap())];
    let hosts: &[&str] = &["--host", "fixture-toml,fixture-json"];
    let files = [repo.join(TOML), repo.join(JSON)];
    applied(&env, &repo, home, "", hosts);
    for file in &files {
        fs::remove_file(file).unwrap();
    }
    applied(&env, &repo, home, "", USER);
    applied(&env, &repo, &[home[0], V2], "update", USER);
    // What the user scope wrote is no edit for the project.
    applied(&env, &repo, &[home[0], V2], "repair", hosts);
    // Also not for an older build, which knows that text from the other journal only.
    applied(&env, &repo, home, "repair", hosts);
    killed(&env, &repo, &[home[0], (AFTER, "1")], "rollback", USER);
    let held = state(&files);
    for command in ["rollback", "uninstall"] {
        let out = install(&env, &repo, &[home[0], V2], command, hosts, true);
        failed(out, "recovery_pending");
        assert_eq!(state(&files), held);
    }
}

#[test]
fn a_root_that_cannot_be_examined_keeps_its_transaction_pending() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let holder = repo.with_file_name("holder");
    fs::create_dir(&holder).unwrap();
    let other = holder.join("linked");
    git(
        &env,
        &repo,
        &["worktree", "add", "-q", other.to_str().unwrap()],
    );
    applied(&env, &other, &[], "", PROJECT);
    killed(&env, &other, &[V2, (AFTER, "1")], "update", PROJECT);
    chmod(&holder, 0o000);
    if other.symlink_metadata().is_ok() {
        chmod(&holder, 0o700);
        let _ = writeln!(
            std::io::stderr(),
            "NOT-RUN: mode 0000 is searchable (root?)"
        );
        return;
    }
    let out = install(&env, &repo, &[], "repair", PROJECT, true);
    chmod(&holder, 0o700);
    failed(out, "io_error");
    assert!(journal(&env, "project").contains(&"update pending".to_owned()));
}

#[test]
fn what_the_user_wrote_while_a_command_was_pending_is_kept() {
    // Rewritten after a killed uninstall: the text stays, the block comes after it.
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    killed(&env, &repo, &[(AFTER, "3")], "uninstall", PROJECT);
    put(&files[0], "all new\n");
    applied(&env, &repo, &[], "repair", PROJECT);
    let now = string(&files[0]);
    assert!(
        now.starts_with("all new\n\n<!-- >>> blindhunk:agents-md:main "),
        "{now}"
    );

    // Appended while an update was pending: nothing of it is an edit.
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    killed(&env, &repo, &[V2, (BEFORE, "1")], "update", PROJECT);
    let mut now = read(&files[0]);
    now.extend_from_slice(b"appended by the user\n");
    put(&files[0], &now);
    applied(&env, &repo, &[], "repair", PROJECT);
    assert_eq!(read(&files[0]), now);

    // A block deleted while an update was pending comes back, and is no edit.
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    let v1 = string(&files[1]);
    killed(&env, &repo, &[V2, (AFTER, "3")], "update", PROJECT);
    without_block(&files[1], "fixture-toml:hooks");
    applied(&env, &repo, &[], "repair", PROJECT);
    assert_eq!(string(&files[1]), v1);
}

#[test]
fn what_repair_creates_again_has_its_mode_and_order() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    fs::remove_file(&files[1]).unwrap();
    applied(&env, &repo, &[], "repair", PROJECT);
    assert_eq!(state(&files)[1].as_ref().unwrap().1, 0o640);
    // The newest recorded mode, not the first.
    chmod(&files[1], 0o600);
    applied(&env, &repo, &[V2], "update", PROJECT);
    fs::remove_file(&files[1]).unwrap();
    applied(&env, &repo, &[V2], "repair", PROJECT);
    assert_eq!(state(&files)[1].as_ref().unwrap().1, 0o600);

    let env = Env::new();
    let repo = doctor_mixed(&env);
    let toml = repo.join(TOML);
    put(&toml, "a = 1\n");
    let hosts: &[&str] = &["--host", "fixture-toml"];
    applied(&env, &repo, &[], "", hosts);
    without_block(&toml, "fixture-toml:core");
    applied(&env, &repo, &[], "repair", hosts);
    applied(&env, &repo, &[], "uninstall", hosts);
    assert_eq!(string(&toml), "a = 1\n");
}

#[test]
fn a_killed_install_leaves_no_directory_after_repair() {
    for hook in [BEFORE, AFTER] {
        for n in ["1", "2", "3"] {
            let env = Env::new();
            let repo = doctor_mixed(&env);
            let tree = || {
                let mut all = manifest(&repo);
                all.retain(|path, _| !path.starts_with(".git"));
                (all, repo.join(".fixturehost").exists())
            };
            let before = tree();
            killed(&env, &repo, &[(hook, n)], "", PROJECT);
            applied(&env, &repo, &[], "repair", PROJECT);
            assert_eq!(tree(), before, "{hook}={n}");
        }
    }
}

#[test]
fn only_the_pending_files_of_another_root_are_created_again() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = worktree(&env, &repo);
    applied(&env, &other, &[], "", PROJECT);
    let two: &[&str] = &["--host", "agents-md,fixture-toml"];
    killed(&env, &other, &[V2, (BEFORE, "1")], "update", two);
    without_block(&other.join(TOML), "fixture-toml:hooks");
    fs::remove_file(other.join(JSON)).unwrap();
    applied(&env, &repo, &[], "repair", PROJECT);
    assert!(string(&other.join(TOML)).contains("fixture-toml:hooks"));
    assert!(!other.join(JSON).exists());

    // `update` creates no separate file again.
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    fs::remove_file(&files[2]).unwrap();
    applied(&env, &repo, &[V2], "update", PROJECT);
    assert!(!files[2].exists());
}

#[test]
fn the_rerun_line_of_a_command_that_reads_no_policy_names_none() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    for command in ["rollback", "uninstall"] {
        let args = ["install", command, "--policy", "none.toml"];
        let out = call(&env, &repo, &[], &args);
        let said = String::from_utf8(out.stdout).unwrap();
        let rerun = format!("NOT APPLIED, rerun with --yes: blindhunk install {command} --yes\n");
        assert!(said.ends_with(&rerun), "{said}");
    }
}

/// An edit that lands after `repair --yes` read a pending file is kept and reported.
#[test]
fn an_edit_between_the_repair_plan_and_the_restore_is_reported() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    killed(&env, &repo, &[(AFTER, "3")], "", PROJECT);
    let pause = env.root.path().join("pause");
    fs::create_dir(&pause).unwrap();
    let mut cmd = command(&env, &repo, &["install", "repair", "--yes", "--json"]);
    cmd.env("BLINDHUNK_TEST_INSTALL_PAUSE_DIR", &pause)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let start = std::time::Instant::now();
    while !pause.join("paused").exists() {
        assert_eq!(child.try_wait().unwrap(), None, "no pause");
        assert!(start.elapsed().as_secs() < 60, "no pause");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    edit(&files[1], "blindhunk_mcp = true", "blindhunk_mcp = false");
    let edited = read(&files[1]);
    fs::write(pause.join("resume"), "").unwrap();
    let out = child.wait_with_output().unwrap();
    let (report, _) = failed(out, "user_modified");
    assert_eq!(action(&report, TOML)["user_modified"], true, "{report}");
    assert_eq!(read(&files[1]), edited);
    let listed = action(&report, TOML);
    assert_eq!(listed["intended_digest"], digest(&files[1]), "{report}");
    assert_eq!(listed["current_digest"], digest(&files[1]), "{report}");
}

/// A block that is put back keeps its place among the recorded ones: `uninstall` still returns
/// the bytes of before the install.
#[test]
fn a_block_that_was_put_back_is_removed_byte_exactly() {
    for (original, command) in [
        (None, "repair"),
        (Some(""), ""),
        (Some("a = 1\n"), "repair"),
    ] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let toml = repo.join(TOML);
        match original {
            Some(text) => put(&toml, text),
            None => fs::remove_file(&toml).unwrap_or_default(),
        }
        let hosts: &[&str] = &["--host", "fixture-toml"];
        applied(&env, &repo, &[], "", hosts);
        without_block(&toml, "fixture-toml:core");
        applied(&env, &repo, &[], command, hosts);
        applied(&env, &repo, &[], "uninstall", hosts);
        let now = fs::read_to_string(&toml).ok();
        assert_eq!(now.as_deref(), original, "{command}");
    }
}

/// `uninstall` keeps a block beside which only a blank line is gone, and `update`, which its
/// remedy names, takes it over.
fn update_then_uninstall(env: &Env, repo: &Path, hosts: &[&str]) {
    let out = install(env, repo, &[], "uninstall", hosts, true);
    let (_, error) = failed(out, "user_modified");
    let update = run_as("update", hosts);
    assert!(text(&error, "remedy").contains(&update), "{error}");
    let report = applied(env, repo, &[], "update", hosts);
    assert!(report["txn_id"].is_string(), "{report}");
    let actions = report["actions"].as_array().unwrap();
    assert!(actions.iter().all(|a| a["action"] == "none"), "{report}");
    applied(env, repo, &[], "uninstall", hosts);
}

#[test]
fn a_lost_blank_line_is_adopted_so_that_uninstall_ends() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let agents = repo.join(AGENTS);
    put(&agents, "mine\n");
    applied(&env, &repo, &[], "", AGENTS_ONLY);
    let alone = string(&agents).split_off("mine\n\n".len());
    put(&agents, alone);
    update_then_uninstall(&env, &repo, AGENTS_ONLY);
    assert_eq!(string(&agents), "");

    // The first of two blocks and the blank line after it.
    let toml = repo.join(TOML);
    let hosts: &[&str] = &["--host", "fixture-toml"];
    applied(&env, &repo, &[], "", hosts);
    let both = string(&toml);
    let second = both.find("# >>> blindhunk:fixture-toml:hooks ").unwrap();
    put(&toml, &both[second..]);
    update_then_uninstall(&env, &repo, hosts);
    assert!(!toml.exists());
}

#[test]
fn rollback_keeps_text_that_is_neither_recorded_nor_its_target() {
    // The line above the block and its blank line are gone after an update.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let agents = repo.join(AGENTS);
    put(&agents, "mine\n");
    applied(&env, &repo, &[], "", AGENTS_ONLY);
    let v1 = string(&agents);
    applied(&env, &repo, &[V2], "update", AGENTS_ONLY);
    let v2 = string(&agents);
    put(&agents, &v2["mine\n\n".len()..]);
    let held = read(&agents);
    let out = install(&env, &repo, &[V2], "rollback", &[], true);
    let (_, error) = failed(out, "user_modified");
    let remedy = text(&error, "remedy");
    assert!(remedy.contains("restore each kept block"), "{error}");
    assert!(remedy.contains("that install put before it"), "{error}");
    let way = format!("then rerun {}", run_as("rollback", AGENTS_ONLY));
    assert!(remedy.ends_with(&way), "{error}");
    assert_eq!(read(&agents), held);
    put(&agents, v2);
    applied(&env, &repo, &[V2], "rollback", AGENTS_ONLY);
    assert_eq!(string(&agents), v1);

    // Another version came with a pull while the journal records the install.
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = state(&files);
    installed(&env, &repo, &files);
    let v1 = files.each_ref().map(|f| read(f));
    for (file, bytes) in files.iter().zip(version_two(installed)) {
        put(file, bytes);
    }
    let held = state(&files);
    let out = install(&env, &repo, &[V2], "rollback", &[], true);
    let (_, error) = failed(out, "user_modified");
    let way = format!("then rerun {}", run_as("rollback", PROJECT));
    assert!(text(&error, "remedy").ends_with(&way), "{error}");
    assert_eq!(state(&files), held);
    for (file, bytes) in files.iter().zip(v1) {
        put(file, bytes);
    }
    applied(&env, &repo, &[V2], "rollback", PROJECT);
    assert_eq!(state(&files), original);
}

#[test]
fn a_repair_that_stays_pending_says_what_it_deleted() {
    for (two_roots, json) in [(false, false), (false, true), (true, false), (true, true)] {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        installed(&env, &repo, &files);
        // What the killed repair created again, and what it did not come to.
        let (made, stuck) = if two_roots {
            let other = worktree(&env, &repo);
            applied(&env, &other, &[], "", PROJECT);
            killed(&env, &other, &[V2, (AFTER, "1")], "update", PROJECT);
            fs::remove_file(other.join(AGENTS)).unwrap();
            fs::remove_file(&files[2]).unwrap();
            (files[2].clone(), other.join(AGENTS))
        } else {
            fs::remove_file(&files[0]).unwrap();
            fs::remove_file(&files[2]).unwrap();
            (files[0].clone(), files[2].clone())
        };
        killed(&env, &repo, &[(AFTER, "1")], "repair", PROJECT);
        assert!(made.exists() && !stuck.exists(), "{two_roots}");
        fs::create_dir(&stuck).unwrap();
        let listed = |report: &Value| {
            let actions = report["actions"].as_array().unwrap();
            let done = actions.iter().filter(|a| a["action"] != "none");
            done.map(|a| (text(a, "action").to_owned(), text(a, "path").to_owned()))
                .collect::<Vec<_>>()
        };
        let deleted = vec![("delete".to_owned(), made.to_str().unwrap().to_owned())];
        let out = install(&env, &repo, &[], "repair", PROJECT, false);
        let (report, _) = failed(out, "unsafe_path");
        assert_eq!(listed(&report), deleted, "{two_roots}: {report}");
        if json {
            let out = install(&env, &repo, &[], "repair", PROJECT, true);
            let (report, _) = failed(out, "unsafe_path");
            assert_eq!(listed(&report), deleted, "{two_roots}: {report}");
            assert_eq!(report["applied"], false, "{report}");
        } else {
            let args = ["install", "repair", "--host", HOSTS, "--yes"];
            let out = call(&env, &repo, &[], &args);
            assert_eq!(out.status.code(), Some(3), "{out:?}");
            let said = String::from_utf8(out.stdout).unwrap();
            let line = format!("as applied:\n  delete {}\n", made.display());
            assert!(said.ends_with(&line), "{said}");
            assert!(!said.contains("nothing to change"), "{said}");
        }
        assert!(!made.exists(), "{two_roots}");
        assert!(journal(&env, "project").contains(&"repair pending".to_owned()));
    }
}

/// The pending files are back and their transaction is aborted when the write of what is missing
/// fails: that is told beside the error.
#[test]
fn a_repair_whose_own_write_fails_says_what_it_put_back() {
    for json in [false, true] {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        installed(&env, &repo, &files);
        let v1 = state(&files);
        fs::remove_file(&files[2]).unwrap();
        killed(&env, &repo, &[V2, (AFTER, "1")], "update", PROJECT);
        let fail: Vars = &[(FAIL, "1")];
        let out = if json {
            install(&env, &repo, fail, "repair", PROJECT, true)
        } else {
            let args = ["install", "repair", "--host", HOSTS, "--yes"];
            call(&env, &repo, fail, &args)
        };
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        let said = String::from_utf8(out.stdout).unwrap();
        if json {
            let report: Value = serde_json::from_str(&said).unwrap();
            assert_eq!(report["applied"], false, "{report}");
            assert_eq!(report["aborted"].as_array().unwrap().len(), 1, "{report}");
            assert_eq!(
                action(&report, AGENTS)["action"],
                "replace-block",
                "{report}"
            );
            assert!(!said.contains("blindhunk.json"), "{said}");
        } else {
            let line = format!("as applied:\n  replace-block {}\n", files[0].display());
            assert!(said.ends_with(&line), "{said}");
            assert!(said.contains(" is marked aborted\n"), "{said}");
        }
        assert_eq!(state(&files)[..2], v1[..2]);
        assert!(!files[2].exists());
    }
}

/// Also when the journal refuses to end the pending transaction.
#[test]
fn a_repair_that_cannot_end_the_transaction_says_what_it_put_back() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    let v1 = state(&files);
    killed(&env, &repo, &[V2, (AFTER, "1")], "update", PROJECT);
    let conn = Connection::open(&databases(&env)[0]).unwrap();
    conn.execute(
        "CREATE TRIGGER held BEFORE UPDATE ON transactions BEGIN SELECT RAISE(ABORT, 'held'); END",
        [],
    )
    .unwrap();
    drop(conn);
    let args = ["install", "repair", "--host", HOSTS, "--yes"];
    let out = call(&env, &repo, &[], &args);
    assert_ne!(out.status.code(), Some(0), "{out:?}");
    let said = String::from_utf8(out.stdout).unwrap();
    let line = format!("as applied:\n  replace-block {}\n", files[0].display());
    assert!(said.ends_with(&line), "{said}");
    assert_eq!(state(&files), v1);
}

/// A fault after the write leaves the transaction pending, and the file that it wrote is told.
#[test]
fn a_file_that_was_put_back_before_a_fault_is_told() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    killed(&env, &repo, &[V2, (AFTER, "1")], "update", PROJECT);
    // The files are put back last first: the third step is AGENTS.md.
    let fail: Vars = &[(FAIL, "3")];
    let out = install(&env, &repo, fail, "repair", PROJECT, true);
    let (report, _) = failed(out, "io_error");
    assert_eq!(
        action(&report, AGENTS)["action"],
        "replace-block",
        "{report}"
    );
    assert!(journal(&env, "project").contains(&"update pending".to_owned()));
}

#[test]
fn an_interrupted_publish_is_previewed_as_it_is_repaired() {
    for edited in [false, true] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let agents = repo.join(AGENTS);
        fs::remove_file(&agents).unwrap();
        killed(&env, &repo, &[(BEFORE, "1")], "", AGENTS_ONLY);
        fs::hard_link(repo.join(&temps(&repo)[0]), &agents).unwrap();
        if edited {
            let mut now = read(&agents);
            now.extend_from_slice(b"mine\n");
            fs::write(&agents, now).unwrap();
        }
        let left = edited.then(|| json!(blake3::hash(b"mine\n").to_hex().to_string()));
        let told = |report: &Value| {
            let listed = action(report, AGENTS);
            (
                listed["action"] != "delete",
                listed["intended_digest"].clone(),
                listed["user_modified"].clone(),
            )
        };
        let expected = (edited, left.clone().unwrap_or(Value::Null), json!(false));
        let preview = ok(install(&env, &repo, &[], "repair", AGENTS_ONLY, false));
        assert_eq!(told(&preview), expected, "{preview}");
        let report = applied(&env, &repo, &[], "repair", AGENTS_ONLY);
        assert_eq!(told(&report), expected, "{report}");
        assert_eq!(digest(&agents), left.unwrap_or(Value::Null));
        assert_eq!(temps(&repo), Vec::<PathBuf>::new());
    }
}

#[test]
fn rollback_names_only_the_hosts_that_it_changes() {
    let pulled = version_two(installed);
    let refused = |env: &Env, repo: &Path, hosts: &[&str]| {
        let out = install(env, repo, &[V2], "rollback", hosts, true);
        let (_, error) = failed(out, "rollback_unavailable");
        text(&error, "remedy").to_owned()
    };
    // The block of one host came with a pull, so the update only took it over.
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    put(&files[0], &pulled[0]);
    applied(&env, &repo, &[V2], "update", PROJECT);
    let report = applied(&env, &repo, &[V2], "rollback", &[]);
    let said = notes(&report);
    assert!(
        said.contains("only took over what agents-md holds"),
        "{report}"
    );
    let remedy = refused(&env, &repo, &[]);
    assert!(remedy.starts_with("nothing to roll back"), "{remedy}");
    assert!(!remedy.contains("--host"), "{remedy}");

    // The file of one host is gone, so the rollback of it would change nothing.
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let two: &[&str] = &["--host", "agents-md,fixture-json"];
    applied(&env, &repo, &[], "", two);
    fs::remove_file(&files[0]).unwrap();
    applied(&env, &repo, &[], "rollback", &[]);
    let remedy = refused(&env, &repo, &[]);
    assert!(!remedy.contains("agents-md"), "{remedy}");

    // The newest update only took text over: the text names what `--host` still rolls back.
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = state(&files);
    installed(&env, &repo, &files);
    put(&files[0], &pulled[0]);
    applied(&env, &repo, &[V2], "update", AGENTS_ONLY);
    let report = applied(&env, &repo, &[V2], "rollback", &[]);
    let others: &[&str] = &["--host", "fixture-toml,fixture-json"];
    assert!(
        notes(&report).contains(&run_as("rollback", others)),
        "{report}"
    );
    applied(&env, &repo, &[V2], "rollback", others);
    assert_eq!(state(&files)[1..], original[1..]);
}

#[test]
fn update_is_named_only_where_it_takes_the_files_over() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    let v1 = files.each_ref().map(|f| read(f));
    applied(&env, &repo, &[V2], "update", PROJECT);
    let v2 = files.each_ref().map(|f| read(f));
    // The older build reads the files of the newer one.
    let report = ok(install(&env, &repo, &[], "", PROJECT, false));
    let said = notes(&report);
    assert!(said.contains("upgrade blindhunk"), "{report}");
    assert!(!said.contains("install update"), "{report}");
    for (file, bytes) in files.iter().zip(&v1) {
        put(file, bytes);
    }
    let out = install(&env, &repo, &[], "uninstall", PROJECT, true);
    let (report, error) = failed(out, "user_modified");
    let remedy = text(&error, "remedy");
    assert!(remedy.contains("upgrade blindhunk"), "{error}");
    assert!(!remedy.contains("install update"), "{error}");
    assert!(!notes(&report).contains("install update"), "{report}");
    assert!(notes(&report).contains("upgrade blindhunk"), "{report}");
    // Once for a file of two blocks.
    let once =
        |report: &Value, what: &str| text(action(report, TOML), "note").matches(what).count();
    assert_eq!(once(&report, "upgrade blindhunk"), 1, "{report}");
    // The newer build takes the older text over, as its remedy says.
    let out = install(&env, &repo, &[V2], "uninstall", PROJECT, true);
    let (report, error) = failed(out, "user_modified");
    assert_eq!(once(&report, "takes it over"), 1, "{report}");
    let update = run_as("update", PROJECT);
    assert!(text(&error, "remedy").contains(&update), "{error}");
    applied(&env, &repo, &[V2], "update", PROJECT);
    assert_eq!(files.each_ref().map(|f| read(f)), v2);
    applied(&env, &repo, &[V2], "uninstall", PROJECT);
}

/// The refused `command`, its error, the `--yes` command that its remedy quotes, run by a shell
/// as it is printed, and `command` again in the same shell: it has to exit 0.
fn follows(env: &Env, cwd: &Path, vars: Vars, command: &[&str]) -> (Value, Value) {
    let mut args = command.to_vec();
    args.extend(["--yes", "--json"]);
    let (_, error) = failed(call(env, cwd, vars, &args), "recovery_pending");
    let remedy = text(&error, "remedy").to_owned();
    let repair = remedy
        .split('`')
        .find(|part| part.contains("blindhunk install repair") && part.contains("--yes"))
        .unwrap_or_else(|| panic!("{remedy}"));
    let script = format!(
        "blindhunk() {{ \"$BH\" \"$@\"; }}\n{repair} >/dev/null || exit 9\nblindhunk {}",
        args.join(" ")
    );
    let mut sh = std::process::Command::new("/bin/sh");
    confine(env, cwd, sh.args(["-c", &script]));
    let out = sh
        .envs(vars.iter().copied())
        .env("BH", env!("CARGO_BIN_EXE_blindhunk"))
        .output()
        .unwrap();
    (ok(out), error)
}

/// A repair that this run opens the journal of is named plainly: it repairs every root from here,
/// also one that is not there any more (DEC-055 (4)).
#[test]
fn the_remedy_for_another_root_of_the_journal_is_the_plain_repair() {
    let uninstall: &[&str] = &["install", "uninstall", "--host", HOSTS];
    for ends in ["there", "gone", "taken"] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let linked = worktree(&env, &repo);
        let at = |root: &Path| [AGENTS, TOML, JSON].map(|rel| root.join(rel));
        let original = state(&at(&repo));
        applied(&env, &repo, &[], "", PROJECT);
        applied(&env, &linked, &[], "", PROJECT);
        let theirs = state(&at(&linked));
        killed(&env, &linked, &[V2, (AFTER, "1")], "update", PROJECT);
        if ends != "there" {
            fs::remove_dir_all(&linked).unwrap();
        }
        if ends == "taken" {
            fs::create_dir(&linked).unwrap();
            git(&env, &linked, &["init", "-q"]);
        }
        let (_, error) = follows(&env, &repo, &[], uninstall);
        let remedy = text(&error, "remedy");
        assert!(!remedy.contains("cd "), "{ends}: {error}");
        assert!(remedy.contains("doctor --fix --yes"), "{ends}: {error}");
        assert_eq!(error["details"]["root"], Value::Null, "{ends}: {error}");
        let below = format!("its files are below `{}`", linked.display());
        assert!(text(&error, "message").contains(&below), "{ends}: {error}");
        assert_eq!(state(&at(&repo)), original, "{ends}");
        if ends == "there" {
            assert_eq!(state(&at(&linked)), theirs);
        }
        if ends == "taken" {
            // The unrelated repository at that path gets no block of this journal.
            let names = fs::read_dir(&linked)
                .unwrap()
                .map(|e| e.unwrap().file_name());
            assert_eq!(names.collect::<Vec<_>>(), [".git"]);
        }
    }

    // The user scope has one journal, wherever the HOME of the interrupted run is now.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let old = elsewhere(&env, "old-home", false);
    let new = old.with_file_name("new-home");
    let user: &[&str] = &["--host", "fixture-json", "--scope", "user"];
    let at: Vars = &[("HOME", old.to_str().unwrap()), (AFTER, "1")];
    killed(&env, &repo, at, "", user);
    fs::rename(&old, &new).unwrap();
    let at: Vars = &[("HOME", new.to_str().unwrap())];
    let args = [&["install", "uninstall"], user].concat();
    let (_, error) = follows(&env, &repo, at, &args);
    let remedy = text(&error, "remedy");
    assert!(!remedy.contains("HOME="), "{error}");
    assert_eq!(error["details"]["root"], Value::Null, "{error}");
}

/// The journal of the project that is HOME is not the one that a `repair` elsewhere opens.
#[test]
fn the_remedy_for_another_directory_goes_there() {
    let user: &[&str] = &["--host", "fixture-json", "--scope", "user"];
    let args = [&["install", "uninstall"], user].concat();
    let json: &[&str] = &["--host", "fixture-json"];
    for of_worktree in [false, true] {
        let env = Env::new();
        let home = elsewhere(&env, "ho me's", true);
        let other = elsewhere(&env, "second", true);
        let at: Vars = &[("HOME", home.to_str().unwrap())];
        let root = if of_worktree {
            git(&env, &home, &["commit", "-q", "--allow-empty", "-m", "c"]);
            worktree(&env, &home)
        } else {
            home.clone()
        };
        killed(&env, &root, &[at[0], (AFTER, "1")], "", json);
        if of_worktree {
            fs::remove_dir_all(&root).unwrap();
        }
        let (_, error) = follows(&env, &other, at, &args);
        let remedy = text(&error, "remedy");
        let quoted = home.to_str().unwrap().replace('\'', "'\\''");
        let way = format!("`(cd '{quoted}' && blindhunk install repair --yes)`");
        assert!(remedy.contains(&way), "{of_worktree}: {remedy}");
        assert!(!remedy.contains("doctor"), "{remedy}");
        assert_eq!(error["details"]["root"], home.to_str().unwrap(), "{error}");
        let named = format!("`blindhunk install repair --yes` in `{}`", home.display());
        assert!(text(&error, "message").contains(&named), "{error}");
    }
}

/// An editor saves between the read and the rename of a restore: that file was not put back.
#[test]
fn a_file_edited_before_its_restore_is_not_told_as_put_back() {
    for json in [true, false] {
        let env = Env::new();
        let (repo, files) = mixed(&env);
        installed(&env, &repo, &files);
        killed(&env, &repo, &[V2, (AFTER, "1")], "update", PROJECT);
        // The files are put back last first: the third step is AGENTS.md.
        let touch: Vars = &[("BLINDHUNK_TEST_INSTALL_TOUCH_BEFORE_RENAME", "3")];
        let mut args = vec!["install", "repair", "--yes"];
        args.extend(json.then_some("--json"));
        let out = call(&env, &repo, touch, &args);
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        let said = String::from_utf8(out.stdout).unwrap();
        if json {
            let report: Value = serde_json::from_str(&said).unwrap();
            let listed = action(&report, AGENTS);
            assert_eq!(listed["action"], "none", "{report}");
            assert_eq!(listed["current_digest"], digest(&files[0]), "{report}");
            assert_eq!(listed["intended_digest"], digest(&files[0]), "{report}");
        } else {
            let line = format!("replace-block {}", files[0].display());
            let after = said
                .split_once("as applied:")
                .map_or("", |(_, after)| after);
            assert!(!after.contains(&line), "{said}");
        }
    }
}

/// The other scope of a project that is HOME records the files: a hint names that scope.
#[test]
fn a_note_names_the_scope_that_records_the_files() {
    for (by, asks) in [("user", "project"), ("project", "user")] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let home: Vars = &[("HOME", repo.to_str().unwrap())];
        let of = |scope: &str| {
            let mut args = vec!["--host", "fixture-toml"];
            args.extend((scope == "user").then_some("--scope"));
            args.extend((scope == "user").then_some("user"));
            args
        };
        let before = state(&[repo.join(TOML)]);
        applied(&env, &repo, home, "", &of(by));
        for command in ["update", "uninstall"] {
            let report = applied(&env, &repo, home, command, &of(asks));
            let said = notes(&report);
            let way = run_as("uninstall", &of(by));
            assert!(said.contains(&way), "{by}: {report}");
            assert!(
                said.contains(&format!("the {by} scope records")),
                "{report}"
            );
            assert!(!said.contains("by hand"), "{by}: {report}");
            // That `uninstall` keeps an edited block, so no more is promised.
            assert!(
                said.contains("removes there what you did not edit"),
                "{said}"
            );
        }
        // Plain `install` reads the journal of its own scope only.
        let report = ok(install(&env, &repo, &[home[0], V2], "", &of(asks), false));
        let said = notes(&report);
        assert!(said.contains("no journal row of this scope"), "{report}");
        applied(&env, &repo, home, "uninstall", &of(by));
        assert_eq!(state(&[repo.join(TOML)]), before, "{by}");
    }

    // From another directory, the command of the project scope goes to HOME.
    let env = Env::new();
    let home = elsewhere(&env, "ho me's", true);
    let other = elsewhere(&env, "second", true);
    let at: Vars = &[("HOME", home.to_str().unwrap())];
    let user: &[&str] = &["--host", "fixture-toml", "--scope", "user"];
    applied(&env, &home, at, "", &["--host", "fixture-toml"]);
    let said = notes(&applied(&env, &other, at, "uninstall", user));
    let command = said
        .split('`')
        .find(|part| part.contains("blindhunk install uninstall"))
        .unwrap();
    let script = format!("blindhunk() {{ \"$BH\" \"$@\"; }}\n{command}");
    let script = script.replace("--host fixture-toml", "--host fixture-toml --yes");
    let mut sh = std::process::Command::new("/bin/sh");
    confine(&env, &other, sh.args(["-c", &script]));
    let out = sh
        .envs(at.iter().copied())
        .env("BH", env!("CARGO_BIN_EXE_blindhunk"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(!home.join(TOML).exists(), "{said}");
}

#[test]
fn update_is_named_only_where_it_takes_the_whole_file_over() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let toml: &[&str] = &["--host", "fixture-toml"];
    applied(&env, &repo, &[], "", toml);
    let v1 = read(&files[1]);
    applied(&env, &repo, &[V2], "update", toml);
    put(&files[1], &v1);
    edit(&files[1], "blindhunk_mcp", "blindhunk_mine");
    let held = read(&files[1]);
    let out = install(&env, &repo, &[V2], "uninstall", toml, true);
    let (report, error) = failed(out, "user_modified");
    assert!(
        !text(&error, "remedy").contains("install update"),
        "{error}"
    );
    assert!(!notes(&report).contains("install update"), "{report}");
    assert_eq!(read(&files[1]), held);
    failed(
        install(&env, &repo, &[V2], "update", toml, true),
        "user_modified",
    );

    // `core` came with a clone and has no row, `hooks` was installed here.
    let text_of = String::from_utf8(v1).unwrap();
    let end = "# <<< blindhunk:fixture-toml:core";
    let end = text_of.find(end).unwrap();
    let end = end + text_of[end..].find('\n').unwrap() + 1;
    let env = Env::new();
    let (repo, files) = mixed(&env);
    put(&files[1], &text_of[..end]);
    applied(&env, &repo, &[], "", toml);
    let report = ok(install(&env, &repo, &[V2], "", toml, false));
    let said = text(action(&report, TOML), "note");
    assert!(said.contains("remove it by hand"), "{report}");
    assert!(!said.contains("install update"), "{report}");
}

#[test]
fn the_count_of_a_failed_repair_is_of_what_it_lists() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    fs::remove_file(&files[2]).unwrap();
    killed(&env, &repo, &[V2, (AFTER, "1")], "update", PROJECT);
    edit(&files[0], "<!-- <<< blindhunk", "mine\n<!-- <<< blindhunk");
    let out = install(&env, &repo, &[(FAIL, "1")], "repair", PROJECT, true);
    let (report, _) = failed(out, "io_error");
    let listed = report["actions"].as_array().unwrap().len();
    assert_eq!(listed, 2, "{report}");
    let count = format!("{listed} file(s) processed, 1 of them kept unchanged");
    assert!(notes(&report).contains(&count), "{report}");
    assert_eq!(report["host_trust_prompt"], "none", "{report}");
}

#[test]
fn a_remedy_repeats_the_policy_and_only_accepted_hosts() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let policy = env.root.path().join("my policy.toml");
    put(&policy, "");
    killed(&env, &repo, &[(AFTER, "1")], "", PROJECT);
    let flag = format!("--policy='{}'", policy.display());
    for command in ["", "update", "uninstall"] {
        let space = if command.is_empty() { "" } else { " " };
        let mut args = vec!["install"];
        args.extend((!command.is_empty()).then_some(command));
        args.extend(["--host", "agents-md", "--policy", policy.to_str().unwrap()]);
        args.extend(["--json", "--yes"]);
        let (_, error) = failed(call(&env, &repo, &[], &args), "recovery_pending");
        let read = command != "uninstall";
        let held = if read {
            format!(" {flag}")
        } else {
            String::new()
        };
        let way = format!("then rerun `blindhunk install{space}{command} --host agents-md{held}`");
        assert!(text(&error, "remedy").ends_with(&way), "{error}");
    }

    // A host that nothing accepted stands in no command.
    let plain = elsewhere(&env, "plain", false);
    put(&plain.join(".git"), "gitdir: /nonexistent/blindhunk\n");
    let out = install(&env, &plain, &[], "", &["--host", "x`; touch pwn; `"], true);
    let (_, error) = failed(out, "git_failed");
    assert!(!text(&error, "remedy").contains("pwn"), "{error}");
}

#[test]
fn a_line_appended_after_a_killed_uninstall_is_no_edit() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    killed(&env, &repo, &[(BEFORE, "1")], "uninstall", PROJECT);
    let mut now = read(&files[0]);
    now.extend_from_slice(b"appended by the user\n");
    put(&files[0], &now);
    applied(&env, &repo, &[], "repair", PROJECT);
    assert_eq!(read(&files[0]), now);
}

/// Blocks that no journal row records, as a clone of a committed repository has them: `install`
/// writes nothing there, so no note names it or `install update` alone.
#[test]
fn a_note_names_no_command_that_would_change_nothing() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    installed(&env, &repo, &files);
    let v1 = files.each_ref().map(|f| read(f));
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let original = state(&files);
    for (file, bytes) in files.iter().zip(&v1) {
        put(file, bytes);
    }
    for command in ["uninstall", "update", "rollback", "repair"] {
        for hosts in [PROJECT, &[]] {
            let report = ok(install(&env, &repo, &[], command, hosts, true));
            let said = notes(&report);
            assert!(!said.contains("installs it"), "{command}: {report}");
            if command != "repair" {
                assert!(said.contains("by hand"), "{command}: {report}");
            }
        }
    }
    // By hand, as the notes say.
    let by_hand = |files: &[PathBuf; 3]| {
        fs::remove_file(&files[2]).unwrap();
        put(&files[0], original[0].as_ref().unwrap().0.as_bytes());
        put(&files[1], original[1].as_ref().unwrap().0.as_bytes());
    };
    by_hand(&files);
    let report = ok(install(&env, &repo, &[], "uninstall", PROJECT, true));
    assert!(notes(&report).contains("installs it"), "{report}");

    // The journal wrote these, and records nothing of them any more.
    applied(&env, &repo, &[], "", PROJECT);
    applied(&env, &repo, &[], "uninstall", PROJECT);
    for (file, bytes) in files.iter().zip(&v1) {
        put(file, bytes);
    }
    let out = install(&env, &repo, &[], "rollback", PROJECT, true);
    let (_, error) = failed(out, "rollback_unavailable");
    let remedy = text(&error, "remedy");
    assert!(!remedy.contains("blindhunk install --"), "{error}");
    assert!(!remedy.contains("install update"), "{error}");
    let report = ok(install(&env, &repo, &[V2], "", PROJECT, false));
    let said = notes(&report);
    assert!(!said.contains("install update"), "{report}");
    let named = said.matches("by hand").count() + said.matches("aside").count();
    assert_eq!(named, 3, "{report}");
    by_hand(&files);
    applied(&env, &repo, &[V2], "", PROJECT);
    applied(&env, &repo, &[V2], "uninstall", PROJECT);
    assert_eq!(state(&files)[..2], original[..2]);
}

/// `--yes --json` shows the plan on stderr before it writes (PRD section 4, INV-003): every path,
/// also when the apply fails, none where nothing is written; an error stays the last line.
#[test]
fn a_json_apply_shows_the_plan_on_stderr_first() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    let shown = |vars: Vars, args: &[&str], code: i32| {
        let args = [args, &["--yes", "--json"]].concat();
        let out = call(&env, &repo, vars, &args);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
        if code == 0 {
            serde_json::from_slice::<Value>(&out.stdout).unwrap();
        }
        String::from_utf8(out.stderr).unwrap()
    };
    let names = |said: &str| {
        for file in &files {
            assert!(said.contains(file.to_str().unwrap()), "{said}");
        }
    };

    let fix = shown(&[], &["doctor", "--fix"], 0);
    assert!(fix.contains("mechanical store-dirs\n"), "{fix}");
    assert!(fix.contains("    path: "), "{fix}");
    let init = shown(&[], &["init"], 0);
    let file = repo.join(".blindhunk.toml");
    assert!(
        init.contains(&format!("writing {}:", file.display())),
        "{init}"
    );
    let install = [&["install"], PROJECT].concat();
    names(&shown(&[], &install, 0));
    assert_eq!(shown(&[], &install, 0), "");

    let update = [&["install", "update"], PROJECT].concat();
    let err = shown(&[V2, (FAIL, "1")], &update, 3);
    names(&err);
    let last = err.lines().last().unwrap();
    let error: Value = serde_json::from_str(last).unwrap_or_else(|_| panic!("{err}"));
    assert!(error["error"]["code"].is_string(), "{err}");

    killed(&env, &repo, &[V2, (AFTER, "1")], "update", PROJECT);
    let fix = shown(&[], &["doctor", "--fix"], 0);
    assert!(fix.contains("mechanical install-repair-project\n"), "{fix}");
    assert!(fix.contains("actions:\n"), "{fix}");
}

#[test]
fn a_host_that_a_newer_build_recorded_is_told_once() {
    let env = Env::new();
    let (repo, _) = mixed(&env);
    let hosts = &["--host", "fixture-toml"];
    applied(&env, &repo, &[V2], "", hosts);
    // The host has two blocks, so two rows.
    let report = applied(&env, &repo, &[], "update", hosts);
    let said = notes(&report);
    assert_eq!(said.matches("newer blindhunk").count(), 1, "{report}");
}

#[test]
fn a_repair_that_lost_the_race_for_a_file_asks_for_a_rerun() {
    let env = Env::new();
    let (repo, _) = mixed(&env);
    killed(&env, &repo, &[(AFTER, "3")], "", PROJECT);
    let touch: Vars = &[("BLINDHUNK_TEST_INSTALL_TOUCH_BEFORE_RENAME", "1")];
    let out = install(&env, &repo, touch, "repair", PROJECT, true);
    let (_, error) = failed(out, "concurrent_edit");
    let remedy = text(&error, "remedy");
    assert!(remedy.contains("rerun"), "{error}");
    assert!(!remedy.contains("make each path"), "{error}");
}

/// Installs the host with a separate file, then makes its journal say what `sql` says.
fn journaled_separate_file(sql: &str) -> (Env, PathBuf) {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    applied(&env, &repo, &[], "", &["--host", "fixture-json"]);
    let changed = Connection::open(&databases(&env)[0])
        .unwrap()
        .execute(sql, [])
        .unwrap();
    assert!(changed > 0, "{sql}");
    (env, repo)
}

/// The arms of `rollback` and `uninstall` for a separate file that the journals of this build's
/// own writes never lead to.
#[test]
fn a_separate_file_follows_a_journal_of_another_build() {
    const HOST: &[&str] = &["--host", "fixture-json"];
    const OLD: &str = "{\"old\": true}\n";
    let other = "UPDATE files SET prev_region = CAST('{\"old\": true}\n' AS BLOB) WHERE block = ''";
    let dropped = "UPDATE files SET prev_region = new_region, new_region = NULL, post_digest = NULL \
                   WHERE block = ''";

    // An update replaced the file: `rollback` puts the text of before back.
    let (env, repo) = journaled_separate_file(other);
    applied(&env, &repo, &[], "rollback", HOST);
    assert_eq!(fs::read_to_string(repo.join(JSON)).unwrap(), OLD);
    let db = &databases(&env)[0];
    let reverted = "SELECT t.kind FROM transactions r JOIN transactions t ON t.id = r.rollback_of";
    assert_eq!(column(db, reverted), ["install"]);
    // The file holds that text already, is gone, or holds another one.
    let (env, repo) = journaled_separate_file(other);
    fs::write(repo.join(JSON), OLD).unwrap();
    let report = applied(&env, &repo, &[], "rollback", HOST);
    assert_eq!(action(&report, JSON)["action"], "none", "{report}");
    let (env, repo) = journaled_separate_file(other);
    fs::remove_file(repo.join(JSON)).unwrap();
    let report = applied(&env, &repo, &[], "rollback", HOST);
    assert!(notes(&report).contains("the file is not there"), "{report}");
    assert!(!repo.join(JSON).exists());
    let (env, repo) = journaled_separate_file(other);
    fs::write(repo.join(JSON), "mine\n").unwrap();
    let out = install(&env, &repo, &[], "rollback", HOST, true);
    failed(out, "user_modified");
    assert_eq!(fs::read_to_string(repo.join(JSON)).unwrap(), "mine\n");

    // An update dropped the file: `rollback` brings it back, takes it over, or leaves another.
    let (env, repo) = journaled_separate_file(dropped);
    let written = fs::read(repo.join(JSON)).unwrap();
    fs::remove_file(repo.join(JSON)).unwrap();
    let report = applied(&env, &repo, &[], "rollback", HOST);
    assert_eq!(fs::read(repo.join(JSON)).ok(), Some(written), "{report}");
    let (env, repo) = journaled_separate_file(dropped);
    let report = applied(&env, &repo, &[], "rollback", HOST);
    assert_eq!(action(&report, JSON)["action"], "none", "{report}");
    let (env, repo) = journaled_separate_file(dropped);
    fs::write(repo.join(JSON), "mine\n").unwrap();
    let out = install(&env, &repo, &[], "rollback", HOST, true);
    let (report, _) = failed(out, "user_modified");
    assert!(
        notes(&report).contains("another file is there now"),
        "{report}"
    );

    // A file that the journal does not record as created stays.
    let (env, repo) = journaled_separate_file("UPDATE files SET created = 0 WHERE block = ''");
    let out = install(&env, &repo, &[], "uninstall", HOST, true);
    let (report, _) = failed(out, "user_modified");
    let said = "install did not create the file as it is now";
    assert!(notes(&report).contains(said), "{report}");
    assert!(repo.join(JSON).exists());
}

/// The same directory reached through a link above it is not another directory.
#[test]
fn a_worktree_below_a_linked_parent_is_restored() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let parent = repo.with_file_name("p");
    let other = parent.join("w");
    git(
        &env,
        &repo,
        &["worktree", "add", "-q", other.to_str().unwrap()],
    );
    let at = [AGENTS, TOML, JSON].map(|rel| other.join(rel));
    applied(&env, &other, &[], "", PROJECT);
    let installed = state(&at);
    killed(&env, &other, &[V2, (AFTER, "1")], "update", PROJECT);
    let moved = repo.with_file_name("p2");
    fs::rename(&parent, &moved).unwrap();
    symlink(&moved, &parent).unwrap();
    for yes in [false, true] {
        let report = ok(install(&env, &repo, &[], "repair", PROJECT, yes));
        assert!(notes(&report).contains("is repaired there"), "{report}");
    }
    assert_eq!(state(&at), installed);
}

#[test]
fn a_worktree_without_any_file_of_the_transaction_gets_none_back() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = worktree(&env, &repo);
    let at = [AGENTS, TOML, JSON].map(|rel| other.join(rel));
    applied(&env, &other, &[], "", PROJECT);
    killed(&env, &other, &[V2, (AFTER, "1")], "update", PROJECT);
    for file in at
        .clone()
        .into_iter()
        .chain(temps(&other).iter().map(|t| other.join(t)))
    {
        fs::remove_file(file).unwrap();
    }
    for yes in [false, true] {
        let report = ok(install(&env, &repo, &[], "repair", PROJECT, yes));
        assert!(notes(&report).contains("may have moved"), "{report}");
        assert!(
            notes(&report).contains("it is only marked aborted"),
            "{report}"
        );
    }
    assert!(at.iter().all(|file| !file.exists()), "{:?}", state(&at));
    assert_eq!(
        journal(&env, "project"),
        ["install committed", "update aborted"]
    );
}

#[test]
fn a_repair_that_meets_a_block_without_a_row_says_where_it_is_recorded() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    applied(&env, &repo, &[], "", PROJECT);
    let moved = repo.with_file_name("moved");
    fs::rename(&repo, &moved).unwrap();
    let report = applied(&env, &moved, &[], "repair", PROJECT);
    assert!(notes(&report).contains("nothing to repair"), "{report}");
    assert!(notes(&report).contains("another journal"), "{report}");
}

#[test]
fn an_unsure_old_worktree_names_the_way_out() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = worktree(&env, &repo);
    applied(&env, &other, &[], "", PROJECT);
    killed(&env, &other, &[V2, (AFTER, "1")], "update", PROJECT);
    put(&other.join(".git"), "gitdir: /nonexistent/blindhunk\n");
    let out = install(&env, &repo, &[], "repair", PROJECT, true);
    let (_, error) = failed(out, "git_failed");
    let message = text(&error, "message");
    assert!(message.contains("removing that directory"), "{error}");
}

#[test]
fn a_repair_that_cannot_end_its_transaction_says_it_may_be_pending() {
    let env = Env::new();
    let (repo, files) = mixed(&env);
    killed(&env, &repo, &[(AFTER, "1")], "", PROJECT);
    let db = databases(&env).remove(0);
    let ids = column(&db, "SELECT id FROM transactions");
    let sql = "CREATE TRIGGER t BEFORE UPDATE ON transactions BEGIN SELECT RAISE(ABORT, 'no'); END";
    Connection::open(&db).unwrap().execute_batch(sql).unwrap();
    let out = install(&env, &repo, &[], "repair", PROJECT, true);
    let (_, error) = failed(out, "store_error");
    assert!(
        text(&error, "message").contains("may be pending"),
        "{error}"
    );
    assert_eq!(error["details"]["txn_id"], ids[0], "{error}");
    let paths = error["details"]["paths"].to_string();
    assert!(paths.contains(files[0].to_str().unwrap()), "{error}");
    let remedy = text(&error, "remedy");
    assert!(remedy.contains("blindhunk install repair --yes"), "{error}");
}

/// A read error of the journal of the project that is HOME names a `repair` that opens it.
#[test]
fn an_unreadable_journal_of_the_home_is_repaired_in_its_directory() {
    let env = Env::new();
    let home = elsewhere(&env, "ho me's", true);
    let other = elsewhere(&env, "second", true);
    let at: Vars = &[("HOME", home.to_str().unwrap())];
    applied(&env, &home, at, "", &["--host", "fixture-json"]);
    // What a killed writer leaves: a log without its index.
    let db = databases(&env).remove(0);
    let beside = |suffix: &str| PathBuf::from(format!("{}{suffix}", db.display()));
    let writer = Connection::open(&db).unwrap();
    let sql = "PRAGMA journal_mode=WAL; CREATE TABLE z (x); INSERT INTO z VALUES (1)";
    writer.execute_batch(sql).unwrap();
    let held = ["", "-wal"].map(|suffix| (beside(suffix), fs::read(beside(suffix)).unwrap()));
    drop(writer);
    for (path, bytes) in held {
        put(&path, bytes);
    }
    let args = ["install", "uninstall", "--host", "fixture-json", "--scope"];
    let args = [&args[..], &["user", "--yes", "--json"]].concat();
    let (_, error) = failed(call(&env, &other, at, &args), "store_error");
    let quoted = home.to_str().unwrap().replace('\'', "'\\''");
    let way = format!("`(cd '{quoted}' && blindhunk install repair --yes)`");
    assert!(text(&error, "remedy").contains(&way), "{error}");
    assert!(text(&error, "message").contains(&way), "{error}");
    assert_eq!(error["details"]["root"], home.to_str().unwrap(), "{error}");
    applied(&env, &home, at, "repair", &["--host", "fixture-json"]);
    ok(call(&env, &other, at, &args));
}

/// What a killed writer leaves beside `db`: a log without its index.
fn leftover_log(db: &Path) {
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    let writer = Connection::open(db).unwrap();
    let sql = "PRAGMA journal_mode=WAL; CREATE TABLE z (x); INSERT INTO z VALUES (1)";
    writer.execute_batch(sql).unwrap();
    let held = [db.to_owned(), wal].map(|path| (fs::read(&path).unwrap(), path));
    drop(writer);
    for (bytes, path) in held {
        put(&path, bytes);
    }
}

/// A file that the transaction itself deleted is no sign that the worktree moved (DEC-059 (8)).
#[test]
fn a_killed_delete_in_a_linked_worktree_is_restored_from_the_main_one() {
    for (action, fix) in [
        ("uninstall", false),
        ("rollback", false),
        ("uninstall", true),
    ] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let other = worktree(&env, &repo);
        let at = [other.join(AGENTS)];
        fs::remove_file(&at[0]).unwrap();
        applied(&env, &other, &[], "", AGENTS_ONLY);
        chmod(&at[0], 0o600);
        let installed = state(&at);
        killed(&env, &other, &[(AFTER, "1")], action, AGENTS_ONLY);
        assert_eq!(state(&at), [None], "{action}");
        if fix {
            let out = call(&env, &repo, &[], &["doctor", "--fix", "--yes"]);
            assert_eq!(out.status.code(), Some(0), "{out:?}");
        } else {
            let report = applied(&env, &repo, &[], "repair", AGENTS_ONLY);
            assert!(notes(&report).contains("is repaired there"), "{report}");
        }
        assert_eq!(state(&at), installed, "{action} {fix}");
    }
}

/// DEC-058 (1): a link in the place of the root keeps the transaction pending.
#[test]
fn a_link_in_place_of_a_worktree_keeps_its_transaction_pending() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let other = worktree(&env, &repo);
    let at = [AGENTS, TOML, JSON].map(|rel| other.join(rel));
    applied(&env, &other, &[], "", PROJECT);
    let installed = state(&at);
    killed(&env, &other, &[V2, (AFTER, "1")], "update", PROJECT);
    let away = repo.with_file_name("away");
    fs::rename(&other, &away).unwrap();
    symlink(repo.with_file_name("unmounted"), &other).unwrap();
    let out = install(&env, &repo, &[], "repair", PROJECT, true);
    failed(out, "io_error");
    assert_eq!(
        journal(&env, "project"),
        ["install committed", "update pending"]
    );
    fs::remove_file(&other).unwrap();
    fs::rename(&away, &other).unwrap();
    applied(&env, &repo, &[], "repair", PROJECT);
    assert_eq!(state(&at), installed);
}

#[test]
fn a_file_that_a_repair_puts_back_says_where_it_was_recorded() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    fs::remove_file(repo.join(AGENTS)).unwrap();
    applied(&env, &repo, &[], "", AGENTS_ONLY);
    killed(&env, &repo, &[(AFTER, "1")], "uninstall", AGENTS_ONLY);
    for yes in [false, true] {
        let report = ok(install(&env, &repo, &[], "repair", AGENTS_ONLY, yes));
        assert_eq!(action(&report, AGENTS)["action"], "create", "{report}");
        let said = "an install at this path recorded it";
        assert!(notes(&report).contains(said), "{report}");
    }
}

#[test]
fn a_home_that_is_not_utf8_is_named_without_a_panic() {
    let env = Env::new();
    let top = env.root.path().canonicalize().unwrap();
    let home = top.join(OsStr::from_bytes(b"h\xffx"));
    fs::create_dir(&home).unwrap();
    git(&env, &home, &["init", "-q"]);
    let other = elsewhere(&env, "second", true);
    put(&home.join(".blindhunk.toml"), "schema_version = 1\n");
    let at_home = |cwd: &Path, args: &[&str]| {
        let mut cmd = command(&env, cwd, args);
        cmd.env("HOME", &home).output().unwrap()
    };
    let out = at_home(&home, &["config", "approve"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    leftover_log(&databases(&env).remove(0));
    let args = ["install", "uninstall", "--scope", "user", "--yes", "--json"];
    let (_, error) = failed(at_home(&other, &args), "store_error");
    assert_eq!(
        error["details"]["root"],
        home.display().to_string(),
        "{error}"
    );
}

#[test]
fn the_yes_run_names_the_repair_that_the_preview_names() {
    let env = Env::new();
    let home = elsewhere(&env, "the home", true);
    let at: Vars = &[("HOME", home.to_str().unwrap())];
    let user = ["--host", "fixture-json", "--scope", "user"];
    applied(&env, &home, at, "", &user);
    let db = databases(&env)
        .into_iter()
        .find(|db| db.parent().unwrap().ends_with("user"));
    leftover_log(&db.unwrap());
    let args = ["install", "uninstall", "--host", "fixture-json", "--json"];
    for yes in [&[][..], &["--yes"]] {
        let args = [&args[..], yes].concat();
        let (_, error) = failed(call(&env, &home, at, &args), "store_error");
        let way = "`blindhunk install repair --scope user --yes`";
        assert!(text(&error, "remedy").contains(way), "{yes:?}: {error}");
    }
}

#[test]
fn a_hint_without_a_readable_configuration_promises_no_install() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    put(
        &env.blindhunk_home.join("config/config.toml"),
        "nonsense = 1\n",
    );
    let report = ok(install(&env, &repo, &[], "uninstall", AGENTS_ONLY, false));
    let said = "installs it unless the configuration switches it off";
    assert!(notes(&report).contains(said), "{report}");
}

#[test]
fn a_switched_off_host_keeps_what_an_install_recorded_in_order() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let agents = repo.join(AGENTS);
    let config = env.blindhunk_home.join("config/config.toml");
    let item = |vars: Vars, id: &str| {
        let out = call(&env, &repo, vars, &["doctor", "--json"]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let domains = report["domains"].as_array().unwrap().iter();
        let items = domains
            .filter(|d| d["name"] == "adapters")
            .flat_map(|d| d["items"].as_array().unwrap());
        let found = items.into_iter().find(|i| i["id"] == id);
        found.unwrap().clone()
    };
    applied(&env, &repo, &[], "", AGENTS_ONLY);
    let v1 = read(&agents);
    let off = "schema_version = 1\n[integration]\nskills = false\nhooks = false\nmcp = \"off\"\n";
    put(&config, off);
    // The version 2 journal, and the block of version 1 back in the file.
    applied(&env, &repo, &[V2], "update", AGENTS_ONLY);
    let v2 = read(&agents);
    put(&agents, &v1);
    let found = item(&[V2], "agents-md");
    assert_eq!(found["remedy"], "blindhunk install update", "{found}");
    applied(&env, &repo, &[V2], "update", AGENTS_ONLY);
    assert_eq!(read(&agents), v2);
    applied(&env, &repo, &[V2], "uninstall", AGENTS_ONLY);
    assert!(!string(&agents).contains("blindhunk:"));

    // Nothing of the host is in the file, so it is not asked to parse.
    put(&repo.join(TOML), "a = = 1\n");
    let found = item(&[], "fixture-toml");
    assert_eq!(found["status"], "missing", "{found}");
    assert!(text(&found, "remedy").starts_with("set "), "{found}");

    // A separate file of a switched-off host is judged like a block.
    let json = &["--host", "fixture-json"];
    fs::remove_file(&config).unwrap();
    applied(&env, &repo, &[], "", json);
    put(&config, off);
    let report = ok(install(&env, &repo, &[], "", json, false));
    let removes = "`blindhunk install uninstall --host fixture-json` removes it";
    assert!(notes(&report).contains(removes), "{report}");
    edit(&repo.join(JSON), "true", "false");
    let out = install(&env, &repo, &[], "", json, true);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("removes it"));
}

#[test]
fn a_home_that_may_have_moved_is_not_called_a_worktree() {
    let env = Env::new();
    let home = elsewhere(&env, "first", true);
    let other = elsewhere(&env, "second", true);
    let at: Vars = &[("HOME", home.to_str().unwrap())];
    let user = ["--host", "fixture-json", "--scope", "user"];
    applied(&env, &home, at, "", &user);
    let vars = [at[0], V2, (AFTER, "1")];
    killed(&env, &home, &vars, "update", &user);
    fs::remove_file(home.join(JSON)).unwrap();
    let at: Vars = &[("HOME", other.to_str().unwrap())];
    let report = ok(install(&env, &other, at, "repair", &user, false));
    let said = "so the home directory may have moved";
    assert!(notes(&report).contains(said), "{report}");
}
