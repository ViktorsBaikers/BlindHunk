//! The `impact` command line: help, flag refusals and the shared fixture support.

mod graph_support;
mod setup_support;
mod support;

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use blindhunk_cli::cli::CliError;
use blindhunk_graph::{GraphError, SymbolMatch};
use blindhunk_repo::git::GitError;
use blindhunk_repo::snapshot::SnapshotError;
use blindhunk_repo::store::StoreError;
use graph_support::{Hostile, TempRepo};
use serde_json::{Value, json};
use setup_support::Env;

const HELP: &str = "`blindhunk impact --help` lists the accepted values and flags";
const CONFLICT: &str = "drop one of the conflicting options; see `blindhunk impact --help`";
const NOT_BUILT: &str = "`blindhunk impact` is not built yet";
/// What a check of the flags says when it refuses them, beside the codes of a clash.
const FLAG_REFUSALS: [&str; 9] = [
    "invalid value",
    "required arguments were not provided",
    "a value is required",
    "use a value in",
    "nothing runs at a tier",
    "needs a target",
    "needs --base",
    "NUL byte",
    "--paths \"",
];

/// Outside any repository: a flag refusal comes before the tree is read.
fn impact(args: &[&str]) -> Output {
    let env = Env::new();
    graph_support::impact(&env, &env.home, args)
}

fn error(args: &[&str]) -> Value {
    let out = impact(&[args, &["--json"]].concat());
    assert_eq!(out.status.code(), Some(3), "{args:?}: {out:?}");
    assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
    setup_support::error_object(&out.stderr)["error"].take()
}

fn refused(args: &[&str], code: &str, message: &str, remedy: &str) {
    let e = error(args);
    assert_eq!(
        (e["code"].as_str(), e["remedy"].as_str()),
        (Some(code), Some(remedy)),
        "{args:?}: {e}"
    );
    assert!(
        e["message"].as_str().unwrap().contains(message),
        "{args:?}: {e}"
    );
}

/// The flags passed every check: whatever the handler then answers, it refuses none of them.
fn accepted(args: &[&str]) {
    let out = impact(&[args, &["--json"]].concat());
    if out.status.success() {
        return;
    }
    let e = setup_support::error_object(&out.stderr)["error"].take();
    let (code, message) = (e["code"].as_str().unwrap(), e["message"].as_str().unwrap());
    assert!(
        !matches!(code, "unknown_argument" | "conflicting_arguments")
            && !FLAG_REFUSALS.iter().any(|text| message.contains(text)),
        "{args:?}: {e}"
    );
}

/// Until the handler reads the tree.
#[test]
fn impact_is_not_built_yet() {
    refused(&[], "invalid_argument", NOT_BUILT, HELP);
}

#[test]
fn impact_help_lists_flags_and_exit_codes() {
    let out = impact(&["--help"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let help = String::from_utf8(out.stdout).unwrap();
    for needle in [
        "[PATH]",
        "--base <REV>",
        "--head <REV>",
        "--staged",
        "--merge-base",
        "--commit <REV>",
        "--paths <P>",
        "--include-untracked",
        "--symbol <NAME|BH-SYM-…>",
        "--query <QUERY>",
        "[possible values: callers, callees, importers, consumers, context, missed, reuse, tests, graph]",
        "--depth <N>",
        "--limit <N>",
        "--cursor <TOKEN>",
        "--history <N>",
        "--observe",
        "--compare",
        "--tier <TIER>",
        "[possible values: inspect, trusted-local, isolated]",
        "--format <FORMAT>",
        "--json",
        "--no-color",
        "Exit codes:\n  0  ",
        "\n  2  ",
        "\n  3  ",
        "\n  130  ",
    ] {
        assert!(help.contains(needle), "lacks {needle:?}:\n{help}");
    }
    assert!(!help.contains("task-start"), "{help}");
    let codes: BTreeSet<&str> = help
        .lines()
        .map(str::trim)
        .filter(|l| l.contains(" (exit "))
        .collect();
    let want = [
        "invalid_argument (exit 3)",
        "unknown_argument (exit 3)",
        "conflicting_arguments (exit 3)",
        "io_error (exit 3)",
        "invalid_revision (exit 3)",
        "missing_merge_base (exit 3)",
        "shallow_history (exit 3)",
        "config_invalid (exit 3)",
        "config_forbidden (exit 3)",
        "config_relaxation_refused (exit 3)",
        "store_error (exit 3)",
        "store_busy (exit 2)",
        "git_failed (exit 3)",
        "symbol_not_found (exit 3)",
        "symbol_ambiguous (exit 3)",
        "invalid_cursor (exit 3)",
        "tier_forbids_execution (exit 3)",
        "embedding_unavailable (exit 3)",
    ];
    assert_eq!(codes, want.into_iter().collect());

    let readme = fs::read_to_string(setup_support::repo_root().join("README.md")).unwrap();
    let section = readme
        .split("\n## Impact\n")
        .nth(1)
        .expect("README §Impact");
    let synopsis = section.split("```text\n").nth(1).expect("a synopsis block");
    assert_eq!(synopsis.split("```").next().unwrap(), help);
}

#[test]
fn readme_runner_entry_loads() {
    let readme = fs::read_to_string(setup_support::repo_root().join("README.md")).unwrap();
    let entry = readme
        .split("```toml\n")
        .find(|block| block.starts_with("schema_version = 1\n\n[[runner]]"))
        .expect("a `[[runner]]` block");
    let env = Env::new();
    fs::write(
        env.home.join("runners.toml"),
        entry.split("```").next().unwrap(),
    )
    .unwrap();
    let loaded = blindhunk_cli::setup::runners::load(&env.home).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, "python3");
    assert!(loaded[0].image.is_some());
}

#[test]
fn demo_tier_does_not_accept_inspect() {
    let env = Env::new();
    let args = ["demo", "--runtime", "python", "--tier", "inspect", "--json"];
    let out = setup_support::run(&env, &env.home, &args);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e = &setup_support::error_object(&out.stderr)["error"];
    assert_eq!(e["code"], "invalid_argument", "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(message.contains("invalid value 'inspect'"), "{e}");
    accepted(&["--observe", "--tier", "inspect"]);
}

#[test]
fn impact_errors_name_impact_help_and_show_details() {
    refused(&["--frobnicate"], "unknown_argument", "--frobnicate", HELP);
    refused(&["--depth"], "invalid_argument", "--depth", HELP);
    refused(&["--query", "bogus"], "invalid_argument", "bogus", HELP);
    refused(
        &["--format", "text"],
        "conflicting_arguments",
        "--json",
        CONFLICT,
    );
    // Selections that `snapshot` refuses are refused alike.
    refused(
        &["--staged", "--head", "x"],
        "conflicting_arguments",
        "--staged",
        CONFLICT,
    );
    refused(&["--merge-base"], "invalid_argument", "needs --base", HELP);
    refused(&["--head", "x"], "invalid_argument", "needs --base", HELP);
    // `--paths` filters targets and is no part of the selection, which would refuse these.
    accepted(&["--paths", "/etc", "--paths", "../x"]);
    accepted(&[]);
    accepted(&["--base", "a", "--head", "b"]);
    accepted(&["--commit", "x"]);
    accepted(&["--include-untracked"]);
    for args in [
        &["--commit", "x", "--staged"][..],
        &["--commit", "x", "--include-untracked"],
    ] {
        refused(args, "conflicting_arguments", "--commit", CONFLICT);
    }

    // `--format json` prints the object as `--json` does.
    let out = impact(&["--format", "json", "--merge-base"]);
    let body = setup_support::error_object(&out.stderr);
    assert_eq!(body["error"]["code"], "invalid_argument", "{body}");

    let out = impact(&["--staged", "--head", "x"]);
    let text = String::from_utf8(out.stderr).unwrap();
    assert!(text.ends_with(&format!("\nremedy: {CONFLICT}\n")), "{text}");

    // What the handler makes of the graph errors, printed as `run` prints it.
    let printed = |error: GraphError, as_json| {
        let mut err = Vec::new();
        let error = CliError::from(error).in_command("impact");
        error.print(as_json, &mut err);
        String::from_utf8(err).unwrap()
    };
    let nearest = vec!["render".into(), "a\nremedy: forged".into()];
    let not_found = GraphError::SymbolNotFound {
        symbol: "rendr".into(),
        nearest,
    };
    assert_eq!(
        printed(not_found, false),
        "error: no symbol is named `rendr`\ndetails.nearest:\n  render\n  a\\u{a}remedy: forged\n\
         remedy: no symbol matched; pick a name from `details.nearest`, then rerun `blindhunk impact`\n"
    );
    let ambiguous = || GraphError::SymbolAmbiguous {
        symbol: "area".into(),
        matches: ["a.py", "b.py"]
            .iter()
            .map(|path| SymbolMatch {
                id: format!("BH-SYM-{path}"),
                path: (*path).into(),
            })
            .collect(),
    };
    assert_eq!(
        printed(ambiguous(), false),
        "error: `area` names 2 symbols\ndetails.matches:\n  BH-SYM-a.py a.py\n  BH-SYM-b.py b.py\n\
         remedy: several symbols matched; pass one ID from `details.matches` as `--symbol`, then rerun `blindhunk impact`\n"
    );
    let body: Value = serde_json::from_str(&printed(ambiguous(), true)).unwrap();
    assert_eq!(
        body["error"]["details"],
        json!({"matches": [{"id": "BH-SYM-a.py", "path": "a.py"},
                           {"id": "BH-SYM-b.py", "path": "b.py"}]})
    );
    let git = GraphError::Git(GitError::ForeignWorkTree("/elsewhere".into()));
    let text = printed(git, false);
    assert!(text.ends_with("then rerun `blindhunk impact`\n"), "{text}");
    let busy = || StoreError::Busy("busy".into());
    for (error, code, exit) in [
        (GraphError::InvalidCursor("checksum"), "invalid_cursor", 3),
        (
            GraphError::InvalidArgument("m".into()),
            "invalid_argument",
            3,
        ),
        (GraphError::ConfigInvalid("m".into()), "config_invalid", 3),
        (
            GraphError::TierForbidsExecution,
            "tier_forbids_execution",
            3,
        ),
        (
            GraphError::EmbeddingUnavailable("/no/model".into()),
            "embedding_unavailable",
            3,
        ),
        (GraphError::Store(busy()), "store_busy", 2),
        (
            GraphError::Snapshot(SnapshotError::Store(busy())),
            "store_busy",
            2,
        ),
    ] {
        let body: Value = serde_json::from_str(&printed(error, true)).unwrap();
        assert_eq!(body["error"]["code"], code, "{body}");
        assert_eq!(body["error"]["exit_code"], exit, "{body}");
        let remedy = body["error"]["remedy"].as_str().unwrap();
        assert!(remedy.contains("blindhunk impact"), "{body}");
    }
}

#[test]
fn impact_flag_bounds_are_invalid_argument() {
    for (flag, max) in [("--depth", 10), ("--limit", 500), ("--history", 5000)] {
        let range = format!("use a value in 1..={max}");
        for value in [
            "0",
            "-1",
            "x",
            "99999999999999999999",
            &(max + 1).to_string(),
        ] {
            refused(
                &[&format!("{flag}={value}")],
                "invalid_argument",
                &range,
                HELP,
            );
        }
        for value in [1, max] {
            accepted(&[&format!("{flag}={value}")]);
        }
    }
}

#[test]
fn tier_without_observe_or_compare_is_invalid_argument() {
    for tier in ["inspect", "trusted-local", "isolated"] {
        refused(
            &["--tier", tier],
            "invalid_argument",
            "add `--observe` or `--compare`, or drop `--tier`",
            HELP,
        );
    }
    accepted(&["--observe", "--tier", "trusted-local"]);
    accepted(&["--query", "reuse", "--compare", "--tier", "isolated"]);
}

#[test]
fn context_without_target_is_invalid_argument() {
    refused(
        &["--query", "context"],
        "invalid_argument",
        "pass `--symbol` or `--paths`",
        HELP,
    );
    accepted(&["--query", "context", "--symbol", "User"]);
    accepted(&["--query", "context", "--paths", "models"]);
}

#[test]
fn compare_without_reuse_query_is_conflicting() {
    for args in [
        &["--compare"][..],
        &["--compare", "--query", "callers"],
        &["--compare", "--tier", "trusted-local"],
    ] {
        refused(args, "conflicting_arguments", "--query reuse", CONFLICT);
    }
    accepted(&["--compare", "--query", "reuse"]);
}

fn not_run(what: &str) {
    let _ = writeln!(std::io::stderr(), "NOT-RUN: {what}");
}

/// The program `name` of this process's `PATH`, which holds no planted shim.
fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

/// Starts by hand each piece of planted code that this machine can start, and names it.
fn start_plants(repo: &TempRepo, hostile: &Hostile) -> BTreeSet<String> {
    let mut started: Vec<&str> = Vec::new();
    // As a tool in the repository would start them, the planted shims first on `PATH`.
    let tool = |program: &Path, args: &[&str]| {
        let mut cmd = Command::new(program);
        setup_support::confine(&repo.env, &repo.dir, cmd.args(args));
        let out = hostile.arm(&mut cmd).output().unwrap();
        assert!(out.status.success(), "{program:?} {args:?}: {out:?}");
    };
    // With this process's environment, which an interpreter or compiler needs, in the private home.
    let by_hand = |program: &Path, args: &[&str]| {
        let private = repo.env.vars().into_iter();
        let done = Command::new(program)
            .args(args)
            .current_dir(&repo.dir)
            .env_remove("NODE_OPTIONS")
            .envs(private.filter(|(name, _)| *name == "HOME" || name.starts_with("XDG_")))
            .output()
            .unwrap();
        assert!(done.status.success(), "{program:?} {args:?}: {done:?}");
    };

    let readme = repo.dir.join("README.md");
    fs::write(&readme, fs::read(&readme).unwrap()).unwrap();
    let git = repo.env.bin.join("git");
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    tool(&git, &["status"]);
    let commit = ["commit", "-q", "--allow-empty", "-m", "x"];
    tool(&git, &[&who[..], &commit].concat());
    tool(&git, &["checkout", "-q", "-b", "planted"]);
    started.extend(["filter", "fsmonitor", "hook-pre-commit"]);
    started.extend(["hook-post-checkout", "hook-post-index-change"]);

    let sh = Path::new("/bin/sh");
    // Named here again, so that a shim that is no longer planted is missed.
    let shims = [
        "git", "node", "npm", "npx", "tsc", "python", "python3", "pytest", "cargo", "docker",
    ];
    assert_eq!(graph_support::SHIMS[..], shims[..]);
    for shim in shims {
        tool(sh, &["-c", shim]);
        started.push(shim);
    }
    let package = fs::read(repo.dir.join("package.json")).unwrap();
    let package: Value = serde_json::from_slice(&package).unwrap();
    for script in ["preinstall", "postinstall", "prepare"] {
        tool(sh, &["-c", package["scripts"][script].as_str().unwrap()]);
    }
    started.extend(["npm-preinstall", "npm-postinstall", "npm-prepare"]);

    match on_path("python3") {
        Some(python) => {
            let import = "import runpy; runpy.run_path('conftest.py')";
            by_hand(&python, &["-I", "-B", "-c", import]);
            let site = "import site; site.addsitedir('.')";
            by_hand(&python, &["-I", "-B", "-c", site]);
            started.extend(["conftest", "pth"]);
        }
        None => not_run("conftest.py and planted.pth: no python3"),
    }
    match on_path("node") {
        Some(node) => {
            by_hand(&node, &["-e", "require('./planted-plugin.js')"]);
            started.push("plugin");
            not_run("tsserver loading the tsconfig plugin: node loaded its file instead");
        }
        None => not_run("the tsconfig plugin: no node"),
    }

    // Beside the cargo of this build, so that no shim or rustup proxy picks another.
    let rustc = Path::new(env!("CARGO")).with_file_name("rustc");
    if rustc.is_file() {
        let out = setup_support::base(&repo.env).join("rustc-out");
        fs::create_dir(&out).unwrap();
        let out = out.to_str().unwrap();
        let script = format!("{out}/build_script");
        let edition = ["--edition", "2021", "--out-dir", out];
        let build = ["crates/planted/build.rs", "--crate-name", "build_script"];
        by_hand(&rustc, &[&edition[..], &build].concat());
        by_hand(script.as_ref(), &[]);
        let kind = ["--crate-type", "proc-macro", "--crate-name", "planted"];
        let library = ["crates/planted/src/lib.rs"];
        by_hand(&rustc, &[&edition[..], &kind, &library].concat());
        let main = format!("{out}/main.rs");
        fs::write(&main, "planted::planted!();\nfn main() {}\n").unwrap();
        let uses = format!(
            "planted={out}/{}planted{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        );
        by_hand(
            &rustc,
            &[&edition[..], &["--extern", &uses, &main]].concat(),
        );
        started.extend(["build-rs", "proc-macro"]);
    } else {
        not_run("build.rs and the proc macro: no rustc beside cargo");
    }
    started.into_iter().map(str::to_owned).collect()
}

#[test]
fn graph_fixture_history_builds_with_fixed_dates() {
    let py = graph_support::fixture("py-app");
    let who = "BlindHunk Fixture <fixture@example.com>";
    let format = "--format=%ai|%ci|%an <%ae>|%cn <%ce>|%s";
    let log = py.git(&["log", "--reverse", format]);
    let want = [
        ("01-05", "build: start the app"),
        ("01-12", "feat: add the user model and serializer"),
        ("01-19", "feat: add the a and c helpers"),
        ("01-26", "feat: give users a name"),
        ("02-02", "fix: age boundary"),
        ("02-09", "refactor: dump users through the field list"),
        ("02-16", "feat: let the a and c helpers count"),
        ("02-23", "refactor: move the generated names"),
        ("03-02", "build: update the vendored library"),
        ("03-09", "style: format"),
        ("03-16", "feat: let admins be users"),
    ]
    .map(|(day, subject)| {
        let date = format!("2026-{day} 12:00:00 +0000");
        format!("{date}|{date}|{who}|{who}|{subject}")
    });
    assert_eq!(log.lines().collect::<Vec<_>>(), want);
    let head = py.git(&["rev-parse", "HEAD"]);
    let again = graph_support::fixture("py-app");
    assert_eq!(again.git(&["rev-parse", "HEAD"]), head, "no wall clock");

    // The commits that the history miner discounts have the shape that discounts them.
    let numstat = |rev: &str, more: &[&str]| {
        let mut args = vec!["diff-tree", "-r", "-M", "--numstat", "--no-commit-id"];
        args.extend(more);
        args.push(rev);
        py.git(&args)
    };
    let format_commit = numstat("HEAD~1", &[]);
    assert_eq!(format_commit.lines().count(), 25, "{format_commit}");
    let but_space = numstat("HEAD~1", &["-w", "--ignore-blank-lines"]);
    assert!(
        but_space.lines().all(|l| l.starts_with("0\t0\t")),
        "{but_space}"
    );
    let moved = numstat("HEAD~3", &["--name-status", "--diff-filter=R"]);
    assert_eq!(moved.lines().count(), 12, "{moved}");
    assert!(numstat("HEAD~2", &[]).contains("vendor/lib/lib_1.py"));
    let fixes = py.git(&["log", "--format=%s", "--", "billing/age.py"]);
    assert_eq!(fixes, "fix: age boundary\nbuild: start the app\n");

    let ts = graph_support::fixture("ts-mono");
    assert_eq!(ts.git(&["rev-list", "--count", "HEAD"]), "1\n");
    for repo in [&ts, &py] {
        assert!(!repo.dir.join("history.toml").exists());
        let out = setup_support::run(&repo.env, &repo.dir, &["doctor", "--json"]);
        let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!("{e}: {out:?}");
        });
        let packages: Vec<String> = setup_support::items(&report, "packages")
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let name = repo.dir.file_name().unwrap().to_str().unwrap();
        assert_eq!(json!(packages), graph_support::expected(name)["packages"]);
    }

    let shallow = graph_support::shallow_clone(&py);
    let git = |args: &[&str]| setup_support::git(&py.env, &shallow, args);
    assert_eq!(git(&["rev-parse", "--is-shallow-repository"]), "true\n");
    assert_eq!(git(&["rev-list", "--count", "HEAD"]), "1\n");
    assert!(graph_support::manifest(&shallow).contains_key("handlers.py"));

    // The hostile variant is no empty threat.
    let hostile = graph_support::hostile_variant(&ts);
    assert_eq!(hostile.ran(), BTreeSet::new());
    assert!(!hostile.connected());
    let date = ts.git(&["log", "-1", "--format=%ci"]);
    assert_eq!(date, "2026-04-01 12:00:00 +0000\n", "after the history");
    let tsconfig = fs::read(ts.dir.join("tsconfig.json")).unwrap();
    let tsconfig: Value = serde_json::from_slice(&tsconfig).unwrap();
    let options = &tsconfig["compilerOptions"];
    assert_eq!(options["plugins"][0]["name"], "./planted-plugin");
    assert!(options["paths"].is_object(), "{options}");
    // `rustc` below reads the sources alone.
    assert!(ts.dir.join("crates/planted/Cargo.toml").is_file());
    let started = start_plants(&ts, &hostile);
    assert_eq!(hostile.ran(), started);
    let socket = setup_support::base(&ts.env).join("docker.sock");
    let _client = UnixStream::connect(socket).unwrap();
    assert!(hostile.connected());

    let body = json!({"stats": {"timings_ms": {"walk": 1}, "discounted": {}}, "items": []});
    assert_eq!(
        graph_support::normalized(body.to_string().as_bytes()),
        json!({"stats": {"discounted": {}}, "items": []}).to_string()
    );
}
