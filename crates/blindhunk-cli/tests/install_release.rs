//! The shipped command: `install` applies once, in a build with or without the test hooks.

#![cfg(unix)]

mod setup_support;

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
