#![allow(missing_docs, reason = "integration test")]
//! What a build without `test-hooks`, the one that is shipped, reports in the `policy`,
//! `adapters` and `hooks` domains. It holds with the feature too: only release adapters are used.

mod setup_support;

use std::fs;
use std::process::Command;

use serde_json::{Value, json};
use setup_support::{Env, command, doctor_mixed, pairs, repo_root, run};

fn report(mut cmd: Command) -> Value {
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The id and status of the items of a domain, without the adapters of the tests.
fn items(report: &Value, name: &str) -> Vec<(String, String)> {
    let domains = report["domains"].as_array().unwrap();
    let domain = domains.iter().find(|d| d["name"] == name).unwrap();
    let text = |v: &Value| v.as_str().unwrap().to_owned();
    domain["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (text(&i["id"]), text(&i["status"])))
        .filter(|(id, _)| !id.starts_with("fixture-"))
        .collect()
}

#[test]
fn the_release_build_reports_policy_adapters_and_hooks() {
    let env = Env::new();
    let codex = env.home.join(".codex/config.toml");
    fs::create_dir_all(codex.parent().unwrap()).unwrap();
    let fixture = repo_root().join("fixtures/homes/customized/.codex/config.toml");
    fs::write(&codex, fs::read(fixture).unwrap()).unwrap();
    let repo = doctor_mixed(&env);
    let json = |env: &Env| report(command(env, &repo, &["doctor", "--json"]));
    let last = |env: &Env| {
        let out = run(env, &repo, &["doctor"]);
        let text = String::from_utf8(out.stdout).unwrap();
        text.lines().last().unwrap().to_owned()
    };

    let now = json(&env);
    assert_eq!(
        items(&now, "policy"),
        pairs(&[("builtin", "available"), ("repo", "missing")])
    );
    assert_eq!(
        items(&now, "adapters"),
        pairs(&[("agents-md", "missing"), ("codex@user", "incompatible")])
    );
    assert_eq!(items(&now, "hooks"), []);
    assert_eq!(last(&env), "next step: blindhunk init");

    fs::write(repo.join(".blindhunk.toml"), "schema_version = 1\n").unwrap();
    assert_eq!(
        items(&json(&env), "policy"),
        pairs(&[("builtin", "available"), ("repo", "untrusted")])
    );
    assert_eq!(last(&env), "next step: blindhunk config approve");

    let mut unset = command(&env, &repo, &["doctor", "--json"]);
    unset.env_remove("HOME");
    let now = report(unset);
    assert_eq!(
        items(&now, "adapters"),
        pairs(&[("agents-md", "missing"), ("/user-scope", "missing")])
    );
    // Only an adapter of the tests has hooks in the user scope.
    let user = [("/user-scope", "missing")];
    let hooked = if cfg!(feature = "test-hooks") {
        &user[..]
    } else {
        &[]
    };
    assert_eq!(items(&now, "hooks"), pairs(hooked));
    let domains = now["domains"].as_array().unwrap();
    let adapters = domains.iter().find(|d| d["name"] == "adapters").unwrap();
    let scope = adapters["items"].as_array().unwrap().last().unwrap();
    assert_eq!(scope["remedy"], json!("set HOME"));
}

/// The one adapter that is shipped, installed by the shipped `install`.
#[test]
fn the_release_build_agrees_with_a_real_install() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    fs::write(repo.join(".blindhunk.toml"), "schema_version = 1\n").unwrap();
    let approved = run(&env, &repo, &["config", "approve"]);
    assert_eq!(approved.status.code(), Some(0), "{approved:?}");
    let agents = || {
        let now = report(command(&env, &repo, &["doctor", "--json"]));
        let domains = now["domains"].as_array().unwrap().clone();
        let adapters = domains.iter().find(|d| d["name"] == "adapters").unwrap();
        let items = adapters["items"].as_array().unwrap();
        items
            .iter()
            .find(|i| i["id"] == "agents-md")
            .unwrap()
            .clone()
    };
    assert_eq!(agents()["status"], "missing");
    assert_eq!(agents()["remedy"], "blindhunk install --host agents-md");

    let installed = run(&env, &repo, &["install", "--host", "agents-md", "--yes"]);
    assert_eq!(installed.status.code(), Some(0), "{installed:?}");
    assert_eq!(agents()["status"], "available");

    let path = repo.join("AGENTS.md");
    let body = fs::read_to_string(&path).unwrap();
    fs::write(&path, body.replace("what is ready", "what is left")).unwrap();
    assert_eq!(agents()["status"], "unverified");
    let why = agents()["detail"].as_str().unwrap().to_owned();
    assert!(why.contains("does not match its marker"), "{why}");
    let kept = run(&env, &repo, &["install", "--host", "agents-md", "--json"]);
    assert_eq!(kept.status.code(), Some(3), "{kept:?}");
    let plan = String::from_utf8(kept.stdout).unwrap();
    assert!(plan.contains("\"user_modified\": true"), "{plan}");
}

#[test]
fn the_remedies_of_the_listed_fixes_keep_the_policy() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    fs::write(repo.join(".blindhunk.toml"), "schema_version = 1\n").unwrap();
    let approved = run(&env, &repo, &["config", "approve"]);
    assert_eq!(approved.status.code(), Some(0), "{approved:?}");
    let roots = fs::read_dir(env.blindhunk_home.join("data/roots")).unwrap();
    for root in roots {
        let db = root.unwrap().path().join("setup.sqlite");
        fs::remove_file(&db).unwrap();
        fs::create_dir(&db).unwrap();
    }
    let policy = env.root.path().join("policy.toml");
    fs::write(&policy, "schema_version = 1\n").unwrap();
    let mut cmd = command(&env, &repo, &["doctor", "--fix", "--json", "--policy"]);
    cmd.arg(&policy);
    let fixes = report(cmd)["fixes"].clone();
    let remedy = fixes[0]["remedy"].as_str().unwrap();
    let again = format!("rerun blindhunk doctor --policy={}", policy.display());
    assert!(remedy.ends_with(&again), "{fixes}");
}
