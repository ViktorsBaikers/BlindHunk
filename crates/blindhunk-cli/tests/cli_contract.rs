use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use blindhunk_cli::cli::{CliError, ErrorCode};
use blindhunk_cli::native;
use clap::Parser;
use serde_json::Value;

#[cfg(unix)]
mod support;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn bh(args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    Command::new(BIN)
        .env("BLINDHUNK_HOME", home.path())
        .args(args)
        .output()
        .expect("spawn blindhunk")
}

/// Asserts the invocation-error contract and returns the `error` object.
fn json_error(out: &Output) -> Value {
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(out.stdout.is_empty(), "stdout: {:?}", out.stdout);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(text.trim_end().lines().count(), 1, "stderr: {text}");
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let e = &v["error"];
    assert_eq!(v.as_object().unwrap().len(), 1);
    assert_eq!(e["exit_code"], 3);
    assert!(e["message"].as_str().is_some_and(|m| !m.is_empty()), "{v}");
    for key in ["remedy", "details"] {
        assert!(e.get(key).is_some(), "missing {key}: {v}");
    }
    assert!(
        e["remedy"].is_null() || e["remedy"].as_str().is_some_and(|r| !r.is_empty()),
        "{v}"
    );
    assert!(e["details"].is_null() || e["details"].is_object(), "{v}");
    assert_eq!(e["retryable"], false, "{v}");
    assert!(
        ErrorCode::ALL.iter().any(|c| e["code"] == c.as_str()),
        "{v}"
    );
    e.clone()
}

#[test]
fn invalid_values_exit_three_with_json_error() {
    let cases: [(&[&str], &str); 8] = [
        (&["demo", "--runtime", "ruby", "--json"], "invalid_argument"),
        (&["demo", "--stage", "bogus", "--json"], "invalid_argument"),
        (
            &["demo", "--variant", "bogus", "--json"],
            "invalid_argument",
        ),
        (&["demo", "--format", "xml", "--json"], "invalid_argument"),
        (
            &["demo", "--format=json", "--runtime", "x"],
            "invalid_argument",
        ),
        (
            &["demo", "--frobnicate", "--format", "json"],
            "unknown_argument",
        ),
        (
            &["demo", "--json", "--format", "text"],
            "conflicting_arguments",
        ),
        (&["frobnicate", "--json"], "unknown_argument"),
    ];
    for (args, code) in cases {
        let out = bh(args);
        assert_eq!(json_error(&out)["code"], code, "{args:?}");
    }
    let e = json_error(&bh(&["demo", "--runtime", "ruby", "--json"]));
    assert_eq!(e["details"]["value"], "ruby");
    assert!(
        e["details"]["argument"]
            .as_str()
            .unwrap()
            .contains("--runtime")
    );
    let e = json_error(&bh(&["demo", "--runtime", "", "--json"]));
    assert!(e["details"]["argument"].is_string());
    assert!(
        e["details"].get("value").is_none(),
        "empty value is omitted: {e}"
    );
    let out = bh(&[]);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&out.stderr).starts_with("error: a subcommand is required\n"),
        "{out:?}"
    );
    let out = bh(&["demo", "--runtime", "ruby"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        text.starts_with("error: ") && !text.starts_with("{"),
        "{text}"
    );
}

#[test]
fn invalid_runtime_message_lists_accepted_values() {
    let e = json_error(&bh(&["demo", "--runtime", "ruby", "--json"]));
    assert_eq!(
        e["message"],
        "invalid value 'ruby' for '--runtime <RUNTIME>'; accepted: native, python, typescript"
    );
}

#[test]
fn missing_value_message_has_no_empty_accepted_list() {
    for flag in ["--output", "--variant", "--fixture-dir", "--replay"] {
        let e = json_error(&bh(&["demo", flag, "--json"]));
        let message = e["message"].as_str().unwrap();
        assert!(
            message.starts_with("a value is required"),
            "{flag}: {message}"
        );
        assert!(!message.contains("accepted:"), "{flag}: {message}");
    }
}

#[test]
fn every_error_code_has_its_exact_remedy() {
    let dir = tempfile::tempdir().unwrap();
    let junk = dir.path().join("junk.json");
    fs::write(&junk, "not json").unwrap();
    let taken = dir.path().join("taken");
    fs::write(&taken, "x").unwrap();
    let missing = dir.path().join("no-such-dir/out.json");
    let (junk, taken, missing) = (
        junk.to_str().unwrap(),
        taken.to_str().unwrap(),
        missing.to_str().unwrap(),
    );
    let invalid = "`blindhunk demo --help` lists the accepted values and flags";
    let cases: [(&[&str], &str, &str); 14] = [
        (
            &[
                "demo",
                "--runtime",
                "native",
                "--tier",
                "trusted-local",
                "--json",
            ],
            "tier_not_applicable",
            "add `--runtime python` or `--runtime typescript`, or drop `--tier` to run the native demo",
        ),
        (
            &[
                "demo",
                "--tier",
                "trusted-local",
                "--replay",
                junk,
                "--json",
            ],
            "conflicting_arguments",
            "drop one of the conflicting options; see `blindhunk demo --help`",
        ),
        (
            &["demo", "--runtime", "ruby", "--json"],
            "invalid_argument",
            invalid,
        ),
        (
            &["demo", "--runtime", "--json"],
            "invalid_argument",
            invalid,
        ),
        (
            &["demo", "--variant", "bogus", "--json"],
            "invalid_argument",
            invalid,
        ),
        (
            &["demo", "--frobnicate", "--json"],
            "unknown_argument",
            "run `blindhunk --help` for the available flags and commands",
        ),
        (
            &["demo", "--json", "--format", "text"],
            "conflicting_arguments",
            "drop one of the conflicting options; see `blindhunk demo --help`",
        ),
        (
            &["demo", "--fixture-dir", "/no/such/dir", "--json"],
            "invalid_fixture",
            "use a directory in the layout docs/fixture-format.md describes",
        ),
        (
            &["demo", "--replay", junk, "--json"],
            "invalid_replay",
            "pass a report written by `blindhunk demo --format json` (schema_version 1)",
        ),
        (
            &["demo", "--output", taken, "--json"],
            "output_exists",
            "choose a path that does not exist; blindhunk never overwrites files",
        ),
        (
            &["demo", "--output", missing, "--json"],
            "io_error",
            "check that the path exists and is writable",
        ),
        (
            &["snapshot", "--format", "xml", "--json"],
            "invalid_argument",
            "`blindhunk snapshot --help` lists the accepted values and flags",
        ),
        (
            &["snapshot", "--format", "text", "--json"],
            "conflicting_arguments",
            "drop one of the conflicting options; see `blindhunk snapshot --help`",
        ),
        (
            &["snapshot", "/no/such/dir", "--json"],
            "io_error",
            "check that the path exists and is readable",
        ),
    ];
    for (args, code, remedy) in cases {
        let e = json_error(&bh(args));
        assert_eq!(
            (e["code"].as_str(), e["remedy"].as_str()),
            (Some(code), Some(remedy)),
            "{args:?}: {e}"
        );
    }
    // `git_failed` needs a git that breaks the plumbing contract: a stub that succeeds silently.
    #[cfg(unix)]
    {
        // Outside `dir`: a git inside the directory being snapshotted is never run.
        let stub_dir = tempfile::tempdir().unwrap();
        let stub = stub_dir.path();
        support::script(&stub.join("git"), "#!/bin/sh\nexit 0\n");
        let out = Command::new(BIN)
            .env("BLINDHUNK_HOME", tempfile::tempdir().unwrap().path())
            .args(["snapshot", "--json"])
            .env("PATH", stub)
            .current_dir(dir.path())
            .output()
            .unwrap();
        let e = json_error(&out);
        assert_eq!(e["code"], "git_failed", "{e}");
        assert_eq!(
            e["remedy"],
            "fix the `git` failure named in the message; if it names none, check that `git --version` reports 2.44 or newer; then rerun, and see `blindhunk snapshot --help`"
        );
        assert_eq!(e["retryable"], false);
    }
    // The nine setup codes; no handler raises them yet, so they are printed as a handler would.
    let setup = [
        (
            ErrorCode::AdapterUnsupported,
            "drop the hosts listed in `details.unsupported` (each names its owner workspace), then rerun `blindhunk install`",
        ),
        (
            ErrorCode::ConfigInvalid,
            "fix the key named in the message, then rerun `blindhunk install`",
        ),
        (
            ErrorCode::ConfigForbidden,
            "remove the forbidden `ai.*` or `core.telemetry` value named in the message, then rerun `blindhunk install`",
        ),
        (
            ErrorCode::ConfigRelaxationRefused,
            "edit the offending layer named in the message so it only tightens the bounding layer, then rerun `blindhunk install`",
        ),
        (
            ErrorCode::ConcurrentEdit,
            "a target changed during `blindhunk install`; rerun it to plan again",
        ),
        (
            ErrorCode::RecoveryPending,
            "an interrupted install is pending (`details.txn_id`, `details.paths`); `blindhunk install repair` previews returning every file to the last committed state and `blindhunk install repair --yes` applies it (or `blindhunk doctor --fix --yes`), then rerun `blindhunk install`",
        ),
        (
            ErrorCode::RollbackUnavailable,
            "nothing to roll back: the latest change was a rollback or an uninstall; run `blindhunk install` or `blindhunk install update` first, then `blindhunk install`",
        ),
        (
            ErrorCode::UserModified,
            "the files in `details.files` were kept unchanged and every other file was processed; restore each kept block to its installed text or delete the whole block with both marker lines, then rerun `blindhunk install`",
        ),
        (
            ErrorCode::UnsafePath,
            "replace the path named in the message (a symlink, a hard link or a file with an ACL) with a plain regular file inside the scope root, then rerun `blindhunk install`",
        ),
    ];
    // The five `impact` codes, printed as its handler would.
    let impact = [
        (
            ErrorCode::SymbolNotFound,
            "no symbol matched; pick a name from `details.nearest`, then rerun `blindhunk impact`",
        ),
        (
            ErrorCode::SymbolAmbiguous,
            "several symbols matched; pass one ID from `details.matches` as `--symbol`, then rerun `blindhunk impact`",
        ),
        (
            ErrorCode::InvalidCursor,
            "the snapshot changed since this cursor was issued; rerun `blindhunk impact` without `--cursor`",
        ),
        (
            ErrorCode::TierForbidsExecution,
            "`--observe` runs project tests and needs an execution tier; rerun `blindhunk impact` with `--tier trusted-local` or `--tier isolated`",
        ),
        (
            ErrorCode::EmbeddingUnavailable,
            "the model file named in the message is missing; fix `model` in the user `embedding.toml` or remove that file to disable embedding, then rerun `blindhunk impact`",
        ),
    ];
    let printed = setup.into_iter().map(|case| ("install", case));
    for (command, (code, remedy)) in printed.chain(impact.map(|case| ("impact", case))) {
        let mut err = Vec::new();
        CliError::new(code, "m")
            .in_command(command)
            .print(true, &mut err);
        let v: Value = serde_json::from_slice(&err).unwrap();
        assert_eq!(
            (
                v["error"]["remedy"].as_str(),
                v["error"]["exit_code"].as_u64()
            ),
            (Some(remedy), Some(3)),
            "{code:?}"
        );
    }
    let out = bh(&[]);
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("error: a subcommand is required\nremedy: {invalid}\n")
    );
    let e = json_error(&bh(&["demo", "--variant", "bogus", "--json"]));
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("accepted: standard"),
        "{e}"
    );
}

#[test]
fn help_and_version_exit_zero() {
    let out = bh(&["--version"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("blindhunk {}\n", env!("CARGO_PKG_VERSION"))
    );
    let out = bh(&["demo", "--help"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty());
    let text = String::from_utf8_lossy(&out.stdout);
    for flag in [
        "--runtime",
        "--stage",
        "--variant",
        "--fixture-dir",
        "--format",
        "--json",
        "--output",
        "--replay",
        "--no-color",
        "--offline",
        "--no-input",
        "--help",
    ] {
        assert!(text.contains(flag), "missing {flag}:\n{text}");
    }
    assert!(text.contains("exit 0 = demonstration matched; per-stage verdicts are data"));
    assert_eq!(bh(&["--help"]).status.code(), Some(0));
    let snapshot = String::from_utf8(bh(&["snapshot", "--help"]).stdout).unwrap();
    for needle in ["no git 2.44 or newer", "exit 3 git_failed"] {
        assert!(snapshot.contains(needle), "{needle}:\n{snapshot}");
    }
    let out = bh(&["demo", "--json", "--help"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty());
}

#[test]
fn output_refuses_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    fs::write(&path, b"keep me").unwrap();
    let p = path.to_str().unwrap();
    let out = bh(&["demo", "--json", "--output", p]);
    assert_eq!(json_error(&out)["code"], "output_exists");
    assert_eq!(fs::read(&path).unwrap(), b"keep me");
    #[cfg(unix)]
    {
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).unwrap();
        let out = bh(&["demo", "--json", "--output", link.to_str().unwrap()]);
        assert_eq!(json_error(&out)["code"], "output_exists");
        assert!(!dir.path().join("nowhere").exists());
    }
    let missing = dir.path().join("no-such-dir/report.json");
    let out = bh(&["demo", "--json", "--output", missing.to_str().unwrap()]);
    assert_eq!(json_error(&out)["code"], "io_error");
}

#[test]
fn output_writes_new_file_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    let out = bh(&["demo", "--json", "--output", path.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
    let report: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(report["schema_version"], 1);
    let text = dir.path().join("report.txt");
    let out = bh(&["demo", "--output", text.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stdout.is_empty());
    let body = fs::read_to_string(&text).unwrap();
    assert!(body.starts_with("blindhunk demo: runtime native"), "{body}");
    assert!(!body.contains('\x1b'));
    let entries = fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(entries, 2);
}

#[test]
fn fixture_dir_refusal_is_json_error() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().to_str().unwrap();
    for runtime in ["python", "typescript"] {
        let out = bh(&["demo", "--runtime", runtime, "--fixture-dir", p, "--json"]);
        let e = json_error(&out);
        assert_eq!(e["code"], "conflicting_arguments", "{runtime}");
        assert!(e["details"].is_null(), "{e}");
        assert!(e["message"].as_str().unwrap().contains("--fixture-dir"));
    }
    let out = bh(&["demo", "--fixture-dir", p, "--json"]);
    assert_eq!(json_error(&out)["code"], "invalid_fixture");
    let out = bh(&["demo", "--fixture-dir", "/no/such/dir", "--json"]);
    assert_eq!(json_error(&out)["code"], "invalid_fixture");
    let out = bh(&["demo", "--runtime", "python", "--fixture-dir", p]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("error: "));
}

#[test]
fn error_codes_documented_in_readme() {
    let readme = fs::read_to_string(root().join("README.md")).unwrap();
    let section = readme
        .split("\n## Errors")
        .nth(1)
        .expect("README has an Errors section");
    let section = section.split("\n## ").next().unwrap();
    let documented: Vec<&str> = section
        .lines()
        .filter_map(|l| l.strip_prefix("| `"))
        .filter_map(|l| l.split('`').next())
        .collect();
    let mut expected: Vec<&str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();
    expected.sort_unstable();
    let mut got = documented.clone();
    got.sort_unstable();
    assert_eq!(
        got, expected,
        "README §Errors table must list exactly the closed set"
    );
}

#[cfg(unix)]
#[test]
fn sigint_with_output_creates_no_file() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let pidfile = scratch.path().join("pids");
    let fake = scratch.path().join("fake-python");
    support::script(
        &fake,
        &format!(
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = -c ] && {{ echo 9.2.0; exit 0; }}; done\nsleep 60 &\necho \"$$ $!\" > {}\nwait\n",
            pidfile.display()
        ),
    );
    let output = scratch.path().join("report.json");
    let home = tempfile::tempdir().unwrap();
    let child = Command::new(BIN)
        .env("BLINDHUNK_HOME", home.path())
        .args([
            "demo",
            "--runtime",
            "python",
            "--format",
            "json",
            "--output",
        ])
        .arg(&output)
        .env("BLINDHUNK_PYTHON", &fake)
        .env("TMPDIR", tmp.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(60);
    while !fs::read_to_string(&pidfile).is_ok_and(|t| t.ends_with('\n')) {
        assert!(Instant::now() < end, "fake interpreter never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let sent = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    assert!(out.stdout.is_empty());
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(err.trim(), "cancelled; 9 cells not run");
    assert!(
        !output.exists(),
        "--output file must not exist after SIGINT"
    );
}

#[test]
fn readme_quickstart_command_exits_as_documented() {
    let readme = fs::read_to_string(root().join("README.md")).unwrap();
    let block = readme
        .split("```quickstart\n")
        .nth(1)
        .and_then(|t| t.split("\n```").next())
        .expect("README has a quickstart block");
    assert_eq!(
        block.lines().count(),
        1,
        "quickstart is one command: {block}"
    );
    let (command, exit) = block
        .split_once("# exit ")
        .expect("quickstart states `# exit N`");
    let mut words = command.split_whitespace();
    let exe = words.next().unwrap();
    assert_eq!(Path::new(exe).file_name().unwrap(), "blindhunk", "{exe}");
    assert!(
        exe.ends_with("target/release/blindhunk"),
        "quickstart uses the release binary: {exe}"
    );
    let out = Command::new(BIN)
        .env("BLINDHUNK_HOME", tempfile::tempdir().unwrap().path())
        .args(words)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(exit.trim().parse().unwrap()),
        "{out:?}"
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("demo verdict:"));
}

#[test]
fn fixture_format_doc_examples_parse() {
    let doc = fs::read_to_string(root().join("docs/fixture-format.md")).unwrap();
    let base = fs::read_to_string(root().join("fixtures/retry/native/production/base/retries.bhx"))
        .unwrap();
    let (mut bhx, mut bhxt) = (0, 0);
    let mut rest = doc.as_str();
    while let Some((_, after)) = rest.split_once("\n```") {
        let (info, body) = after.split_once('\n').unwrap();
        let (code, tail) = body.split_once("\n```").expect("closed fence");
        rest = tail;
        let outcome = match info.trim() {
            "bhx" => {
                bhx += 1;
                native::run_suite("retries", code, "test t: retries(1) == 1\n")
            }
            "bhxt" => {
                bhxt += 1;
                native::run_suite("retries", &base, code)
            }
            _ => continue,
        };
        let outcome =
            outcome.unwrap_or_else(|e| panic!("{info} example:\n{code}\n{}", e.message()));
        assert!(outcome.error.is_none(), "{info} example:\n{code}");
    }
    assert!(
        bhx >= 1 && bhxt >= 1,
        "need both example kinds, saw {bhx} bhx {bhxt} bhxt"
    );
}

fn parse(extra: &[&str]) -> blindhunk_cli::cli::DemoArgs {
    let argv = [&["blindhunk", "demo"][..], extra].concat();
    match blindhunk_cli::cli::Cli::try_parse_from(argv)
        .unwrap()
        .command
    {
        blindhunk_cli::cli::Command::Demo(args) => args,
        other => panic!("expected the demo command: {other:?}"),
    }
}

#[test]
fn no_color_flag_reaches_the_color_decision() {
    use std::ffi::OsStr;
    let color = blindhunk_cli::color_for;
    assert!(color(&parse(&[]), true, None));
    assert!(!color(&parse(&["--no-color"]), true, None), "flag ignored");
    assert!(!color(&parse(&[]), false, None), "needs a terminal");
    assert!(
        !color(&parse(&["--output", "x"]), true, None),
        "files are never coloured"
    );
    assert!(
        !color(&parse(&[]), true, Some(OsStr::new("1"))),
        "NO_COLOR ignored"
    );
    assert!(
        color(&parse(&[]), true, Some(OsStr::new(""))),
        "empty NO_COLOR counts as unset"
    );
}

#[test]
fn build_script_watches_provisioned_roots_but_never_embeds_them() {
    use blindhunk_cli::fixture::{embedded, watched_dirs};
    let watched = watched_dirs();
    for dir in ["", "python", "typescript", "native", "python/suites"] {
        assert!(watched.contains(&dir), "{dir:?} not watched: {watched:?}");
    }
    let provisioned = |p: &str| p.split('/').any(|c| c == ".venv" || c == "node_modules");
    assert!(!watched.iter().any(|d| provisioned(d)), "{watched:?}");
    assert!(!embedded().iter().any(|(p, _)| provisioned(p)));
}
