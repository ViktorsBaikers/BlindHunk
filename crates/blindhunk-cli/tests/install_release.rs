//! The shipped command: `install` applies once, in a build with or without the test hooks.

#![cfg(unix)]

mod setup_support;

use std::fs;

use serde_json::Value;
use setup_support::{Env, doctor_mixed, manifest, run};

#[test]
fn release_install_applies_once() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let plan = |yes: bool| -> Value {
        let mut args = vec!["install", "--host", "agents-md", "--json"];
        args.extend(yes.then_some("--yes"));
        let out = run(&env, &repo, &args);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let before = manifest(&repo);
    assert_eq!(plan(false)["actions"][0]["action"], "insert-block");
    assert_eq!(manifest(&repo), before);
    let applied = plan(true);
    assert_eq!(applied["applied"], true, "{applied}");
    let after = manifest(&repo);
    assert_ne!(after, before);
    let second = plan(true);
    assert_eq!(second["actions"][0]["action"], "none", "{second}");
    assert_eq!(second["applied"], false);
    assert_eq!(manifest(&repo), after);
}

/// DEC-059 (1): a host with every capability switched off gets no block, and `doctor` names the
/// key instead of `install`.
#[test]
fn release_switched_off_host_gets_no_block() {
    const ON: &str = "schema_version = 1\n";
    const OFF: &str = "schema_version = 1\n[integration]\nskills = false\n";
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let project = repo.join(".blindhunk.toml");
    let user = env.blindhunk_home.join("config/config.toml");
    let agents = repo.join("AGENTS.md");
    let ok = |args: &[&str]| {
        let out = run(&env, &repo, args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let json = |args: &[&str]| -> Value { serde_json::from_str(&ok(args)).unwrap() };
    let named = ["install", "--host", "agents-md", "--json"];
    let item = || {
        let report = json(&["doctor", "--json"]);
        let domains = report["domains"].as_array().unwrap().iter();
        let items = domains
            .filter(|d| d["name"] == "adapters")
            .flat_map(|d| d["items"].as_array().unwrap());
        let found = items.into_iter().find(|i| i["id"] == "agents-md");
        found.unwrap().clone()
    };
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let off_in = |layer: &str| {
        let cause = format!("`integration.skills` is `false` in the {layer} layer");
        // With the feature, a run without `--host` also installs the adapters of the tests.
        let before = fs::read(&agents).unwrap();
        for args in [&named[..], &["install", "--yes", "--json"]] {
            let plan = json(args);
            let note = text(&plan["actions"][0]["note"]);
            assert_eq!(plan["actions"][0]["action"], "none", "{plan}");
            assert!(note.contains(&cause), "{note}");
            assert!(!note.contains("uninstall"), "{note}");
        }
        assert_eq!(fs::read(&agents).unwrap(), before);
        let found = item();
        assert_eq!(found["status"], "missing", "{found}");
        assert!(text(&found["detail"]).contains(&cause), "{found}");
        let remedy = text(&found["remedy"]);
        assert!(
            remedy.starts_with("set `integration.skills` to `true` in "),
            "{found}"
        );
        let said = ok(&["doctor"]);
        assert!(!said.contains("next step: blindhunk install"), "{said}");
    };

    // Unapproved, the repository file switches nothing off and is no cause.
    fs::write(&project, OFF).unwrap();
    assert_eq!(json(&named)["actions"][0]["action"], "insert-block");
    let found = item();
    assert!(!found.to_string().contains("integration"), "{found}");

    ok(&["config", "approve"]);
    off_in("repo");

    fs::write(&project, ON).unwrap();
    ok(&["config", "approve"]);
    fs::create_dir_all(user.parent().unwrap()).unwrap();
    fs::write(&user, OFF).unwrap();
    off_in("user");

    // What is installed stays, counts as installed and is named with `uninstall`.
    let original = fs::read(&agents).unwrap();
    fs::remove_file(&user).unwrap();
    ok(&["install", "--yes"]);
    let installed = fs::read(&agents).unwrap();
    fs::write(&user, OFF).unwrap();
    for args in [&named[..], &["install", "--yes", "--json"]] {
        let note = text(&json(args)["actions"][0]["note"]);
        assert!(
            note.contains("`blindhunk install uninstall --host agents-md`"),
            "{note}"
        );
    }
    assert_eq!(fs::read(&agents).unwrap(), installed);
    assert_eq!(item()["status"], "available");
    // A block that was deleted by hand: `install` would not write it, so it is not the way.
    fs::write(&agents, original).unwrap();
    let found = item();
    let remedy = text(&found["remedy"]);
    assert!(
        remedy.starts_with("set `integration.skills` to `true` in "),
        "{found}"
    );
    assert!(!ok(&["doctor"]).contains("next step: blindhunk install"));
}

/// DEC-059 (1): for a switched-off host, no other command promises that `install` installs it.
#[test]
fn release_hints_name_the_key_that_switches_a_host_off() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let run = |args: &[&str]| {
        run(
            &env,
            &repo,
            &[args, &["--host", "agents-md", "--json"]].concat(),
        )
    };
    for args in [
        &["install", "--yes"][..],
        &["install", "uninstall", "--yes"],
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
    }
    let user = env.blindhunk_home.join("config");
    fs::create_dir_all(&user).unwrap();
    let off = "schema_version = 1\n[integration]\nskills = false\n";
    fs::write(user.join("config.toml"), off).unwrap();
    let cause = "`integration.skills` is `false` in the user layer";
    for action in ["update", "uninstall", "rollback"] {
        let out = run(&["install", action]);
        let said = [out.stdout, out.stderr].concat();
        let said = String::from_utf8(said).unwrap();
        assert!(said.contains(cause), "{action}: {said}");
        assert!(!said.contains("installs it"), "{action}: {said}");
    }
}
