#![cfg(unix)]
//! The setup command seam: parsing, help, fixtures and the shared test support.

mod setup_support;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use setup_support::{Env, repo_root, run};

#[test]
fn setup_support_aborts_on_real_home() {
    let mut env = Env::new();
    let link = env.root.path().join("home-link");
    symlink(setup_support::passwd_home(), &link).unwrap();
    let real = [
        setup_support::passwd_home(),
        setup_support::passwd_home().join("."),
        link,
    ]
    .into_iter()
    .chain(std::env::var_os("HOME").map(PathBuf::from));
    for home in real {
        env.home = home.clone();
        let refused = catch_unwind(AssertUnwindSafe(|| {
            env.vars();
        }));
        assert!(refused.is_err(), "accepted {}", home.display());
    }
    // The test process `HOME` counts on its own, also when it is not the password one.
    let other = env.root.path().join("other-home");
    let passwd = env.root.path().join("passwd-home");
    let refused = catch_unwind(|| setup_support::refuse_real_home(&other, &passwd, Some(&other)));
    assert!(refused.is_err());
    // So does the password home, when the process `HOME` was redirected.
    let refused = catch_unwind(|| setup_support::refuse_real_home(&passwd, &passwd, Some(&other)));
    assert!(refused.is_err());
    setup_support::refuse_real_home(&env.root.path().join("home"), &passwd, Some(&other));
}

#[test]
fn a_closed_directory_does_not_outlive_its_env() {
    let env = Env::new();
    let root = env.root.path().to_owned();
    let shut = env.home.join("shut");
    std::fs::create_dir_all(shut.join("in")).unwrap();
    let none = std::os::unix::fs::PermissionsExt::from_mode(0o000);
    std::fs::set_permissions(&shut, none).unwrap();
    drop(env);
    assert!(!root.exists(), "{}", root.display());
}

/// Each setup command line with the error codes its `--help` lists.
const COMMANDS: [(&[&str], &str); 10] = [
    (&["doctor"], DOCTOR),
    (&["init"], INIT),
    (&["install"], INSTALL),
    (&["install", "update"], INSTALL),
    (&["install", "rollback"], INSTALL),
    (&["install", "repair"], INSTALL),
    (&["install", "uninstall"], INSTALL),
    (&["config"], CONFIG),
    (&["config", "explain"], CONFIG),
    (&["config", "approve"], CONFIG),
];
const DOCTOR: &str = "invalid_argument unknown_argument conflicting_arguments io_error \
    adapter_unsupported config_invalid concurrent_edit user_modified unsafe_path store_error \
    store_busy git_failed";
const INIT: &str = "invalid_argument unknown_argument conflicting_arguments output_exists io_error \
    config_invalid config_forbidden config_relaxation_refused unsafe_path store_error store_busy \
    git_failed";
const INSTALL: &str = "invalid_argument unknown_argument conflicting_arguments io_error \
    adapter_unsupported config_invalid config_forbidden config_relaxation_refused concurrent_edit \
    recovery_pending rollback_unavailable user_modified unsafe_path store_error store_busy \
    git_failed";
const CONFIG: &str = "invalid_argument unknown_argument conflicting_arguments io_error \
    config_invalid config_forbidden config_relaxation_refused store_error store_busy git_failed";

#[test]
fn setup_help_lists_commands_and_exit_codes() {
    let env = Env::new();
    let help = |args: &[&str]| {
        let out = run(&env, &env.home, args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let top = help(&["--help"]);
    for command in ["doctor", "init", "install", "config"] {
        assert!(
            top.contains(&format!("\n  {command} ")),
            "{command}:\n{top}"
        );
    }
    assert!(
        top.contains("doctor → init → config approve → install"),
        "{top}"
    );
    for (command, codes) in COMMANDS {
        let text = help(&[command, &["--help"]].concat());
        for needle in [
            "Exit codes:\n  0  ",
            "\n  2  ",
            "\n  3  ",
            "Error codes:",
            "--format",
            "--json",
            "--no-color",
        ] {
            assert!(text.contains(needle), "{command:?} lacks {needle}:\n{text}");
        }
        let listed: BTreeSet<String> = text
            .lines()
            .filter(|l| l.contains("(exit "))
            .map(|l| l.trim().to_owned())
            .collect();
        let expected: BTreeSet<String> = codes
            .split_whitespace()
            .map(|code| format!("{code} (exit {})", if code == "store_busy" { 2 } else { 3 }))
            .collect();
        assert_eq!(listed, expected, "{command:?}");
        if command == ["doctor"] {
            assert!(text.contains("or 130 (cancelled)"), "{text}");
        }
    }

    let lists = |cmd: &str| format!("`blindhunk {cmd} --help` lists the accepted values and flags");
    let drop = "drop one of the conflicting options; see `blindhunk config approve --help`";
    let top_help = "run `blindhunk --help` for the available flags and commands";
    let cases: [(&[&str], &str, String); 15] = [
        (
            &["install", "--scope", "bogus"],
            "invalid_argument",
            lists("install"),
        ),
        (
            &["install", "update", "--scope", "bogus"],
            "invalid_argument",
            lists("install update"),
        ),
        (
            &["install", "rollback", "--scope", "bogus"],
            "invalid_argument",
            lists("install rollback"),
        ),
        (
            &["install", "repair", "--scope", "bogus"],
            "invalid_argument",
            lists("install repair"),
        ),
        (
            &["install", "uninstall", "--scope", "bogus"],
            "invalid_argument",
            lists("install uninstall"),
        ),
        // The subcommand may follow flags, and a value spelled like one is a value.
        (
            &["install", "--host", "x", "update", "--scope", "bogus"],
            "invalid_argument",
            lists("install update"),
        ),
        (
            &["install", "--host", "update", "--scope", "bogus"],
            "invalid_argument",
            lists("install"),
        ),
        (
            &["install", "--scope=", "--", "update"],
            "invalid_argument",
            lists("install"),
        ),
        (&["config"], "invalid_argument", lists("config")),
        (
            &["config", "--json", "explain", "--policy"],
            "invalid_argument",
            lists("config explain"),
        ),
        (
            &["config", "explain", "--format", "xml"],
            "invalid_argument",
            lists("config explain"),
        ),
        (
            &["doctor", "--format", "xml"],
            "invalid_argument",
            lists("doctor"),
        ),
        (
            &["config", "approve", "--format", "text"],
            "conflicting_arguments",
            drop.into(),
        ),
        (
            &["init", "--format", "xml"],
            "invalid_argument",
            lists("init"),
        ),
        (
            &["doctor", "--frobnicate"],
            "unknown_argument",
            top_help.into(),
        ),
    ];
    for (args, code, remedy) in cases {
        let json: &[&str] = if args.contains(&"--json") {
            &[]
        } else {
            &["--json"]
        };
        let out = run(&env, &env.home, &[args, json].concat());
        assert_eq!(out.status.code(), Some(3), "{args:?}: {out:?}");
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(
            (
                error["error"]["code"].as_str(),
                error["error"]["remedy"].as_str()
            ),
            (Some(code), Some(remedy.as_str())),
            "{args:?}: {error}"
        );
    }
}

#[test]
fn fixtures_keep_crlf_and_missing_trailing_newline() {
    let fixtures = repo_root().join("fixtures");
    let settings = fs::read(fixtures.join("homes/customized/.fixturehost/settings.toml")).unwrap();
    let lines: Vec<&[u8]> = settings.split_inclusive(|b| *b == b'\n').collect();
    let (last, ended) = lines.split_last().unwrap();
    assert!(!ended.is_empty() && ended.iter().all(|l| l.ends_with(b"\r\n")));
    assert!(!last.ends_with(b"\n") && !last.ends_with(b"\r"));
    let agents = fs::read(fixtures.join("repos/doctor-mixed/AGENTS.md")).unwrap();
    assert!(!agents.is_empty() && !agents.ends_with(b"\n"));
    let attributes = fs::read_to_string(repo_root().join(".gitattributes")).unwrap();
    for line in ["fixtures/homes/** -text", "fixtures/repos/** -text"] {
        assert!(attributes.lines().any(|l| l == line), "{line}");
    }
    let env = Env::new();
    setup_support::copy_fixture("homes/customized", &env.home);
    let copy = env.home.join(".fixturehost/settings.toml");
    assert_eq!(fs::read(&copy).unwrap(), settings);
    assert_eq!(
        fs::metadata(&copy).unwrap().permissions().mode() & 0o7777,
        0o640
    );
}

#[test]
fn setup_support_builds_repos_and_compares_bytes() {
    let env = Env::new();
    let repo = setup_support::doctor_mixed(&env);
    let git = |args: &[&str]| setup_support::git(&env, &repo, args);
    assert_eq!(
        git(&["rev-parse", "HEAD"]),
        git(&["rev-parse", "origin/main"])
    );
    assert_eq!(git(&["status", "--porcelain"]), "");
    assert_eq!(
        git(&["ls-files"]),
        "AGENTS.md\nCargo.toml\npackages/a/index.js\npackages/a/package.json\npackages/b/b.py\npackages/b/pyproject.toml\n"
    );

    let before = setup_support::manifest(&env.home);
    fs::create_dir(env.home.join("new")).unwrap();
    symlink("/nowhere", env.home.join("link")).unwrap();
    let after = setup_support::manifest(&env.home);
    assert!(before.is_empty());
    assert_eq!(after[Path::new("new")].0, "dir");
    assert_eq!(after[Path::new("link")].0, "link:/nowhere");

    let file = env.home.join("file");
    fs::write(&file, b"a").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    let entry = || setup_support::manifest(&env.home)[Path::new("file")].clone();
    let written = entry();
    fs::write(&file, b"b").unwrap();
    let edited = entry();
    assert_ne!(edited, written, "one byte changed");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert_ne!(entry(), edited, "only the mode changed");

    // Children see the `Env` variables and nothing inherited.
    let given: BTreeSet<String> = env
        .vars()
        .iter()
        .map(|(name, value)| format!("{name}={}", value.display()))
        .collect();
    let printed = |text: &str| text.lines().map(str::to_owned).collect::<BTreeSet<_>>();
    let out = setup_support::confine(&env, &env.home, &mut Command::new("/usr/bin/env"))
        .output()
        .unwrap();
    assert_eq!(printed(&String::from_utf8_lossy(&out.stdout)), given);
    let probe = Env::new();
    fs::remove_file(probe.bin.join("git")).unwrap();
    symlink("/usr/bin/env", probe.bin.join("git")).unwrap();
    let mut expected: BTreeSet<String> = probe
        .vars()
        .iter()
        .map(|(name, value)| format!("{name}={}", value.display()))
        .collect();
    let fixed = [
        "GIT_CONFIG_GLOBAL=/dev/null",
        "GIT_CONFIG_NOSYSTEM=1",
        "LC_ALL=C",
        "GIT_AUTHOR_NAME=t",
        "GIT_AUTHOR_EMAIL=t@example.com",
        "GIT_AUTHOR_DATE=2026-01-01T00:00:00Z",
        "GIT_COMMITTER_NAME=t",
        "GIT_COMMITTER_EMAIL=t@example.com",
        "GIT_COMMITTER_DATE=2026-01-01T00:00:00Z",
    ];
    expected.extend(fixed.map(str::to_owned));
    assert_eq!(
        printed(&setup_support::git(&probe, &probe.home, &[])),
        expected
    );

    // The hard limit: the soft one can be 0 without the hook.
    let limit = setup_support::confine(
        &env,
        &env.home,
        Command::new("/bin/sh").args(["-c", "ulimit -H -c"]),
    )
    .output()
    .unwrap();
    assert_eq!(limit.stdout, b"0\n");

    let block = |open: &str, close: &str, eol: &str| {
        format!(
            "{open}>>> blindhunk:x:main v1 blake3=00 >>>{close}{eol}body{eol}{open}<<< blindhunk:x:main <<<{close}{eol}"
        )
    };
    let outside =
        |text: String| String::from_utf8(setup_support::outside_regions(text.as_bytes())).unwrap();
    let md = block("<!-- ", " -->", "\n");
    let toml = block("# ", "", "\r\n");
    for (after, original) in [
        ("plain\n".to_owned(), "plain\n"),
        (md.clone(), ""),
        (format!("prose\n\n{md}"), "prose"),
        // Before the first table header, then two runs of regions at EOF.
        (
            format!("a = 1\r\n\r\n{toml}[t]\r\nb = 2"),
            "a = 1\r\n[t]\r\nb = 2",
        ),
        (
            format!("a = 1\r\n\r\n{toml}[t]\r\nb = 2\r\n\r\n{toml}"),
            "a = 1\r\n[t]\r\nb = 2",
        ),
        (format!("a = 1\r\n\r\n{toml}\r\n{toml}"), "a = 1"),
    ] {
        assert_eq!(outside(after.clone()), original, "{after:?}");
    }
    assert!(
        catch_unwind(|| setup_support::outside_regions(b"# >>> blindhunk:x:main v1 >>>\n"))
            .is_err()
    );
}

#[test]
fn setup_flags_reach_the_command_from_either_side() {
    use blindhunk_cli::cli::{Cli, Command as Setup, ConfigAction, InstallAction, ScopeArg};
    use clap::Parser;
    let parse = |line: &str| {
        Cli::try_parse_from(line.split(' '))
            .unwrap_or_else(|e| panic!("{line}: {e}"))
            .command
    };
    for line in [
        "blindhunk install --host a,b --host c --scope user update --yes",
        "blindhunk install update --host a,b --host c --scope user --yes",
    ] {
        let Setup::Install(args) = parse(line) else {
            panic!("{line}");
        };
        assert_eq!(args.action, Some(InstallAction::Update), "{line}");
        assert_eq!(args.host, ["a", "b", "c"], "{line}");
        assert_eq!((args.scope, args.yes), (ScopeArg::User, true), "{line}");
    }
    let Setup::Install(args) = parse("blindhunk install") else {
        panic!("not install");
    };
    assert_eq!(
        (args.action, args.scope, args.yes),
        (None, ScopeArg::Project, false)
    );
    for (line, fix, yes) in [
        ("blindhunk doctor", None, false),
        ("blindhunk doctor --fix --yes", Some(None), true),
        (
            "blindhunk doctor --fix prepare-python",
            Some(Some("prepare-python")),
            false,
        ),
    ] {
        let Setup::Doctor(args) = parse(line) else {
            panic!("{line}");
        };
        assert_eq!(args.fix, fix.map(|id| id.map(str::to_owned)), "{line}");
        assert_eq!(args.yes, yes, "{line}");
    }

    let Setup::Init(args) = parse("blindhunk init --dry-run --policy p") else {
        panic!("not init");
    };
    assert_eq!(
        (args.dry_run, args.yes, args.policy.as_deref()),
        (true, false, Some(Path::new("p")))
    );
    assert!(matches!(parse("blindhunk init --yes"), Setup::Init(args) if args.yes));
    let Setup::Doctor(args) = parse("blindhunk doctor --policy p") else {
        panic!("not doctor");
    };
    assert_eq!(args.policy.as_deref(), Some(Path::new("p")));
    let Setup::Config(args) = parse("blindhunk config explain --policy p") else {
        panic!("not config");
    };
    assert!(
        matches!(&args.action, ConfigAction::Explain { policy: Some(p) } if p == Path::new("p")),
        "{args:?}"
    );

    // A flag on both sides of the subcommand would silently replace the first.
    let env = Env::new();
    for line in [
        "install --scope user update --scope project",
        "install --scope=project uninstall --scope=user",
        "install --host a update --host b",
        "install --policy p repair --policy=q",
        "install --yes update --host a --yes",
        "config --format text approve --json",
        "install --no-color update --no-color",
        "config --json approve --json",
        "install --format json update --format text",
    ] {
        let args: Vec<&str> = line.split(' ').collect();
        let out = run(&env, &env.home, &args);
        assert_eq!(out.status.code(), Some(3), "{line}: {out:?}");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(
            text.contains("drop one of the conflicting options"),
            "{line}: {text}"
        );
    }
    // These lines are not refused, whatever else the command answers.
    for line in [
        "install update --host a --host b --scope user --yes --policy p --no-color --format json",
        "install update --scope user --json",
        "install --host a --host b update --json",
        // A value that is spelled like the subcommand is a value.
        "install --host update --host b update --json",
    ] {
        let args: Vec<&str> = line.split(' ').collect();
        let out = run(&env, &env.home, &args);
        let text = String::from_utf8_lossy(&out.stderr);
        for code in ["conflicting_arguments", "unknown_argument"] {
            assert!(!text.contains(code), "{line}: {text}");
        }
    }
}

#[test]
fn setup_handler_errors_name_their_command() {
    let env = Env::new();
    for (command, _) in COMMANDS {
        let name = command.join(" ");
        let out = run(&env, &env.home, &[command, &["--json"]].concat());
        if out.status.success() {
            continue;
        }
        // The error is the last line: a command may warn before it.
        let text = String::from_utf8_lossy(&out.stderr);
        let error: Value = serde_json::from_str(text.lines().last().unwrap_or_default())
            .unwrap_or_else(|e| panic!("{name}: {e}: {out:?}"));
        // A remedy that points at a command, or says that none is known, names this one.
        let remedy = error["error"]["remedy"].as_str().unwrap();
        let points = remedy.contains("the failing blindhunk command")
            || remedy
                .split("`blindhunk ")
                .skip(1)
                .any(|rest| !rest.starts_with('-'));
        let own = remedy.contains(&format!("`blindhunk {name}`"))
            || remedy.contains(&format!("`blindhunk {name} --help`"));
        assert!(own || !points, "{name}: {error}");
    }
}

/// A release build has no host at `--scope user`: no hint may name an install there.
#[cfg(not(feature = "test-hooks"))]
#[test]
fn a_release_build_names_no_install_that_it_refuses() {
    let env = Env::new();
    let repo = setup_support::doctor_mixed(&env);
    for action in ["update", "rollback", "uninstall"] {
        let out = run(&env, &repo, &["install", action, "--scope", "user"]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let said = String::from_utf8(out.stdout).unwrap();
        assert!(said.contains("`blindhunk install` installs it"), "{said}");
        assert!(!said.contains("blindhunk install --scope user"), "{said}");
    }
}
