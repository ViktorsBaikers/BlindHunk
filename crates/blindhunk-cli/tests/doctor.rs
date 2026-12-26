#![allow(missing_docs, reason = "integration test")]
//! `blindhunk doctor`: the repository and machine domains of `doctor.v1`.

mod setup_support;

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Output;

use blindhunk_repo::cache::{self, Cache, CacheKey, Component, Dep, Deps, KeyInputs, Lookup};
use blindhunk_repo::classify::Class;
use blindhunk_repo::snapshot::{Selection, resolve};
use blindhunk_repo::store::setup::SetupScope;
use blindhunk_repo::store::{Location, Store};
use serde_json::{Value, json};
use setup_support::{
    Env, base, command, copy_fixture, counts, doctor_mixed, git, item, items, location, manifest,
    pairs, repo_root, run,
};

const DOMAINS: [&str; 10] = [
    "vcs",
    "packages",
    "languages",
    "manifests",
    "runners",
    "baselines",
    "permissions",
    "policy",
    "adapters",
    "hooks",
];
const DOCKER_REMEDY: &str = "install Docker 29 or newer so that `docker version` succeeds";
const FIX_STORE: &str = "blindhunk doctor --fix --yes";

/// The report of a run that must succeed, checked against the committed schema.
fn parse(out: &Output) -> Value {
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let schema = fs::read_to_string(repo_root().join("schemas/doctor.v1.schema.json")).unwrap();
    let schema: Value = serde_json::from_str(&schema).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(&report)
        .map(|e| e.to_string())
        .collect();
    assert_eq!(errors, Vec::<String>::new());
    let names: Vec<&str> = report["domains"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, DOMAINS);
    for domain in report["domains"].as_array().unwrap() {
        for item in domain["items"].as_array().unwrap() {
            let has_remedy = item["remedy"].as_str().is_some_and(|r| !r.is_empty());
            assert_eq!(item["status"] != "available", has_remedy, "{item}");
        }
    }
    report
}

fn report(env: &Env, cwd: &Path) -> Value {
    parse(&run(env, cwd, &["doctor", "--format", "json"]))
}

fn report_with_path(env: &Env, cwd: &Path, path: &str) -> Value {
    let mut cmd = command(env, cwd, &["doctor", "--json"]);
    parse(&cmd.env("PATH", path).output().unwrap())
}

/// Asserts status, `determined` and remedy of one item.
fn expect(
    report: &Value,
    name: &str,
    id: &str,
    status: &str,
    determined: bool,
    remedy: Option<&str>,
) {
    let item = item(report, name, id);
    assert_eq!(
        (&item["status"], &item["determined"], &item["remedy"]),
        (&json!(status), &json!(determined), &json!(remedy)),
        "{item}"
    );
}

fn write(path: &Path, content: &str, mode: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn doctor_json_validates_and_repo_domains_match() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let report = report(&env, &repo);

    assert_eq!(report["schema_version"], "doctor.v1");
    assert_eq!(report["tier"], "inspect");
    assert_eq!(report["root"]["kind"], "git");
    assert_eq!(report["root"]["path"], repo.to_str().unwrap());
    // The ID under which the store keeps this repository: of its common Git directory.
    assert_eq!(
        report["root"]["root_id"],
        blindhunk_repo::identity::root_id(&repo.join(".git"))
    );
    assert_eq!(
        (&report["fixes"], &report["applied"]),
        (&Value::Null, &Value::Null)
    );
    let ok = "available";
    let table: [(&str, &[(&str, &str)]); 7] = [
        ("vcs", &[("git", ok)]),
        ("packages", &[("packages/a", ok), ("packages/b", ok)]),
        (
            "languages",
            &[("javascript", ok), ("python", ok), ("rust", ok)],
        ),
        (
            "manifests",
            &[
                ("Cargo.toml", ok),
                ("packages/a/package.json", ok),
                ("packages/b/pyproject.toml", ok),
            ],
        ),
        (
            "runners",
            &[
                ("python3", "missing"),
                ("node", "missing"),
                ("docker", "missing"),
            ],
        ),
        (
            "baselines",
            &[("history", ok), ("origin/main", ok), ("main", ok)],
        ),
        ("permissions", &[("store", "missing")]),
    ];
    for (name, expected) in table {
        assert_eq!(items(&report, name), pairs(expected), "{name}");
    }
    expect(
        &report,
        "permissions",
        "store",
        "missing",
        true,
        Some(FIX_STORE),
    );

    // From a subdirectory the root is the work tree.
    let below = self::report(&env, &repo.join("packages/a"));
    assert_eq!(below, report);

    let text = run(&env, &repo, &["doctor"]);
    assert_eq!(text.status.code(), Some(0), "{text:?}");
    let text = String::from_utf8(text.stdout).unwrap();
    for part in [
        "packages: 2 of 2 available, 0 unknown",
        "available    packages/a",
        "missing      docker",
        DOCKER_REMEDY,
    ] {
        assert!(text.contains(part), "{part}\n{text}");
    }
}

#[test]
fn repo_domain_readiness_counts() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let report = report(&env, &repo);
    let table = [
        ("vcs", (1, 1, 0)),
        ("packages", (2, 2, 0)),
        ("languages", (3, 3, 0)),
        ("manifests", (3, 3, 0)),
        ("runners", (0, 3, 0)),
        ("baselines", (3, 3, 0)),
        ("permissions", (0, 1, 0)),
    ];
    for (name, expected) in table {
        assert_eq!(counts(&report, name), expected, "{name}");
    }
}

#[test]
fn docker_absent_is_missing_and_stub_is_unverified() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let absent = report(&env, &repo);
    expect(
        &absent,
        "runners",
        "docker",
        "missing",
        true,
        Some(DOCKER_REMEDY),
    );
    for (id, remedy) in [
        (
            "python3",
            "install Python 3 so that `python3 --version` succeeds",
        ),
        ("node", "install Node.js so that `node --version` succeeds"),
    ] {
        expect(&absent, "runners", id, "missing", true, Some(remedy));
    }

    let ran = base(&env).join("ran");
    let stub = format!("#!/bin/sh\necho ran > '{}'\n", ran.display());
    write(&env.bin.join("docker"), &stub, 0o755);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let host = format!("tcp://{}", listener.local_addr().unwrap());
    let mut cmd = command(&env, &repo, &["doctor", "--json"]);
    let present = parse(&cmd.env("DOCKER_HOST", host).output().unwrap());

    expect(
        &present,
        "runners",
        "docker",
        "unverified",
        false,
        Some(DOCKER_REMEDY),
    );
    assert_eq!(item(&present, "runners", "docker")["version"], "unknown");
    assert_eq!(counts(&present, "runners"), (0, 3, 1));
    assert!(!ran.exists(), "doctor ran the docker stub");
    let accepted = listener.accept().map(|_| ()).map_err(|e| e.kind());
    assert_eq!(accepted, Err(ErrorKind::WouldBlock));
}

#[test]
fn shallow_clone_baseline_missing_with_unshallow_remedy() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&repo.join("second"), "2", 0o644);
    git(&env, &repo, &["add", "second"]);
    git(&env, &repo, &["commit", "-q", "-m", "second"]);
    let shallow = base(&env).join("shallow");
    let url = format!("file://{}", repo.display());
    let target = shallow.to_str().unwrap();
    git(
        &env,
        &base(&env),
        &["clone", "-q", "--depth", "1", &url, target],
    );

    let report = report(&env, &shallow);
    expect(
        &report,
        "baselines",
        "history",
        "missing",
        true,
        Some("git fetch --unshallow"),
    );
    assert_eq!(
        items(&report, "baselines"),
        pairs(&[
            ("history", "missing"),
            ("origin/HEAD", "available"),
            ("origin/main", "available"),
            ("main", "available"),
        ])
    );

    // A repository with no commit resolves no base at all.
    let empty = base(&env).join("empty");
    fs::create_dir(&empty).unwrap();
    git(&env, &empty, &["init", "-q"]);
    let report = self::report(&env, &empty);
    expect(&report, "baselines", "base", "missing", true, Some(NO_BASE));
}

#[test]
fn runner_lookup_skips_repo_dirs_on_path() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let tools = repo.join("tools");
    for name in ["node", "python3", "docker"] {
        write(&tools.join(name), "#!/bin/sh\n", 0o755);
    }
    let (link, linked_file) = (base(&env).join("link"), base(&env).join("linked-file"));
    symlink(&tools, &link).unwrap();
    fs::create_dir(&linked_file).unwrap();
    symlink(tools.join("node"), linked_file.join("node")).unwrap();
    let inside = format!(
        "{}:.:tools::{}:{}:{}",
        tools.display(),
        link.display(),
        linked_file.display(),
        env.bin.display()
    );
    for cwd in [repo.clone(), repo.join("packages/a"), tools.clone()] {
        let report = report_with_path(&env, &cwd, &inside);
        for name in ["python3", "node", "docker"] {
            assert_eq!(
                item(&report, "runners", name)["status"],
                "missing",
                "{name} from {}",
                cwd.display()
            );
        }
    }

    let outside = base(&env).join("outside");
    write(&outside.join("node"), "#!/bin/sh\n", 0o755);
    write(&outside.join("python3"), "not executable", 0o644);
    fs::create_dir(outside.join("docker")).unwrap();
    let path = format!("{inside}:{}", outside.display());
    let report = report_with_path(&env, &repo, &path);
    expect(&report, "runners", "node", "available", true, None);
    let node = item(&report, "runners", "node");
    assert_eq!(node["path"], outside.join("node").to_str().unwrap());
    assert_eq!(node["version"], "unknown");
    assert_eq!(item(&report, "runners", "python3")["status"], "missing");
    assert_eq!(item(&report, "runners", "docker")["status"], "missing");
}

#[test]
fn image_mapping_is_unverified_with_its_remedy() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let tool = base(&env).join("tool");
    write(&tool, "#!/bin/sh\n", 0o755);
    let digest = "0".repeat(64);
    let gone = base(&env).join("gone");
    let toml = format!(
        "schema_version = 1\n\
         [[runner]]\nid = \"boxed\"\nprogram = \"{tool}\"\nimage = \"python@sha256:{digest}\"\nremedy = \"docker pull python\"\n\
         [[runner]]\nid = \"here\"\nprogram = \"{tool}\"\nremedy = \"install here\"\n\
         [[runner]]\nid = \"node\"\nprogram = \"{gone}\"\nremedy = \"install\\ngone\"\n",
        tool = tool.display(),
        gone = gone.display(),
    );
    write(
        &env.blindhunk_home.join("config/runners.toml"),
        &toml,
        0o600,
    );
    let report = report(&env, &repo);
    expect(
        &report,
        "runners",
        "mapping:boxed",
        "unverified",
        false,
        Some("docker pull python"),
    );
    expect(&report, "runners", "mapping:here", "available", true, None);
    // A mapping named like a tool stays apart from it, and its text is escaped.
    expect(
        &report,
        "runners",
        "mapping:node",
        "missing",
        true,
        Some("install\\u{a}gone"),
    );
    for id in ["mapping:boxed", "mapping:here", "mapping:node"] {
        assert_eq!(item(&report, "runners", id)["version"], "unknown");
    }
}

#[test]
fn a_user_file_that_does_not_load_never_ends_the_report() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let config = env.blindhunk_home.join("config");
    let runners = config.join("runners.toml");
    write(&config.join("config.toml"), "][", 0o600);
    write(&runners, "schema_version = 1\nextra = 1\n", 0o600);
    let report = report(&env, &repo);
    let remedy = format!("fix extra in {}", runners.display());
    expect(
        &report,
        "runners",
        "user-runners.toml",
        "incompatible",
        true,
        Some(&remedy),
    );

    fs::remove_file(&runners).unwrap();
    symlink("nowhere", &runners).unwrap();
    let report = self::report(&env, &repo);
    let item = item(&report, "runners", "user-runners.toml");
    assert_eq!(item["status"], "incompatible", "{item}");

    fs::remove_file(&runners).unwrap();
    write(&runners, "schema_version = 1\n", 0o000);
    if fs::read(&runners).is_ok() {
        let _ = writeln!(std::io::stderr(), "NOT-RUN: a 0000 file is readable");
        return;
    }
    let report = self::report(&env, &repo);
    let remedy = format!("fix {}", runners.display());
    expect(
        &report,
        "runners",
        "user-runners.toml",
        "unverified",
        false,
        Some(&remedy),
    );
}

#[test]
fn repo_runners_toml_untrusted_with_move_remedy() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let planted =
        "schema_version = 1\n[[runner]]\nid = \"planted\"\nprogram = \"/bin/sh\"\nremedy = \"x\"\n";
    write(&repo.join("runners.toml"), planted, 0o644);
    write(&repo.join(".blindhunk/runners.toml"), "][", 0o000);
    let remedy = format!(
        "move it to {}",
        env.blindhunk_home.join("config/runners.toml").display()
    );
    // Approving the repository's configuration does not make its runners trusted.
    for approved in [false, true] {
        if approved {
            let config = "schema_version = 1\n[repair]\nmax_iterations = 1\n";
            write(&repo.join(".blindhunk.toml"), config, 0o644);
            let out = run(&env, &repo, &["config", "approve"]);
            assert_eq!(out.status.code(), Some(0), "{out:?}");
        }
        for cwd in [repo.clone(), repo.join("packages/a")] {
            let report = report(&env, &cwd);
            if approved {
                expect(&report, "policy", "repo", "available", true, None);
            }
            for id in ["runners.toml", ".blindhunk/runners.toml"] {
                expect(&report, "runners", id, "untrusted", true, Some(&remedy));
            }
            assert_eq!(counts(&report, "runners"), (0, 5, 0), "nothing was loaded");
        }
    }

    // Run in the configuration directory itself, the user's own file is no repository's.
    write(
        &env.blindhunk_home.join("config/runners.toml"),
        planted,
        0o600,
    );
    let own = report(&env, &env.blindhunk_home.join("config"));
    assert_eq!(
        items(&own, "runners").last().unwrap().0,
        "mapping:planted",
        "{own}"
    );
}

#[test]
fn newer_store_schema_is_incompatible_in_permissions() {
    for db in ["data/user/setup.sqlite", "data/roots/ID/setup.sqlite"]
        .into_iter()
        .chain([
            "data/roots/ID/history.sqlite",
            "cache/roots/ID/cache.sqlite",
        ])
    {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let id = report(&env, &repo)["root"]["root_id"]
            .as_str()
            .unwrap()
            .to_owned();
        drop(Store::open(&location(&env)).unwrap());
        let path = env.blindhunk_home.join(db.replace("ID", &id));
        for dir in path.ancestors().skip(1).take(3) {
            if dir.starts_with(&env.blindhunk_home) && dir != env.blindhunk_home {
                fs::create_dir_all(dir).unwrap();
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        rusqlite::Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 99)
            .unwrap();
        // A mode from the umask would be said first.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let report = report(&env, &repo);
        expect(
            &report,
            "permissions",
            "store",
            "incompatible",
            true,
            Some("upgrade blindhunk"),
        );
        assert_eq!(
            item(&report, "permissions", "store")["path"],
            path.to_str().unwrap()
        );
    }
}

#[test]
fn unverified_store_reads_unverified_in_permissions() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let store = Store::open(&location(&env)).unwrap();
    drop(store.setup(SetupScope::User).unwrap());
    let db = env.blindhunk_home.join("data/user/setup.sqlite");
    let wal = env.blindhunk_home.join("data/user/setup.sqlite-wal");
    write(&wal, "", 0o600);
    let report = report(&env, &repo);
    expect(
        &report,
        "permissions",
        "store",
        "unverified",
        false,
        Some(&recover(&db, REPAIR_USER_STORE, LOST_SETUP)),
    );
    assert_eq!(
        item(&report, "permissions", "store")["reason"],
        "wal_without_shm"
    );
    assert!(
        !env.blindhunk_home
            .join("data/user/setup.sqlite-shm")
            .exists()
    );

    fs::remove_file(&wal).unwrap();
    write(&db, "not a database at all, and long enough", 0o600);
    let report = self::report(&env, &repo);
    let remedy = recover(&db, REPAIR_USER_STORE, LOST_SETUP);
    expect(
        &report,
        "permissions",
        "store",
        "unverified",
        false,
        Some(&remedy),
    );
}

#[test]
fn the_named_command_brings_a_setup_database_back() {
    for user in [false, true] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let id = report(&env, &repo)["root"]["root_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let store = Store::open(&location(&env)).unwrap();
        let (scope, flag) = if user {
            (SetupScope::User, " --scope user")
        } else {
            (SetupScope::Project(&id), "")
        };
        drop(store.setup(scope).unwrap());
        let (dir, step) = if user {
            ("data/user".to_owned(), REPAIR_USER_STORE.to_owned())
        } else {
            (
                format!("data/roots/{id}"),
                format!(
                    "in the directory of {id}, run `blindhunk install repair --yes`, which also ends an unfinished install and creates deleted blocks again; only if that fails, "
                ),
            )
        };
        let db = env.blindhunk_home.join(dir).join("setup.sqlite");
        killed(&db, "wal");
        let now = report(&env, &repo);
        let remedy = recover(&db, &step, LOST_SETUP);
        expect(
            &now,
            "permissions",
            "store",
            "unverified",
            false,
            Some(&remedy),
        );
        let named = format!("blindhunk install repair{flag} --yes");
        assert!(remedy.contains(&named), "{remedy}");
        let args: Vec<&str> = named.split(' ').skip(1).collect();
        let out = run(&env, &repo, &args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let now = report(&env, &repo);
        assert_eq!(
            item(&now, "permissions", "store")["status"],
            "available",
            "{now}"
        );
    }
}

#[test]
fn store_modes_links_and_markers_decide_the_store_item() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let data = env.blindhunk_home.join("data");
    // What holds only a journal and a configuration is no store yet.
    fs::create_dir_all(data.join("journal")).unwrap();
    fs::create_dir_all(data.join("config")).unwrap();
    let report = report(&env, &repo);
    expect(
        &report,
        "permissions",
        "store",
        "missing",
        true,
        Some(FIX_STORE),
    );

    fs::remove_dir_all(&env.blindhunk_home).unwrap();
    drop(Store::open(&location(&env)).unwrap());
    let report = self::report(&env, &repo);
    expect(&report, "permissions", "store", "available", true, None);

    for (path, mode) in [(data.join("key"), 0o644), (data.clone(), 0o755)] {
        let before = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        let report = self::report(&env, &repo);
        expect(
            &report,
            "permissions",
            "store",
            "untrusted",
            true,
            Some(FIX_STORE),
        );
        assert_eq!(
            item(&report, "permissions", "store")["path"],
            path.to_str().unwrap()
        );
        fs::set_permissions(&path, before).unwrap();
    }

    // A directory that cannot be listed leaves the store unknown.
    let roots = data.join("roots");
    fs::create_dir_all(&roots).unwrap();
    if let Some(_mode) = locked(&roots) {
        let report = self::report(&env, &repo);
        expect_store(&report, "unverified", &roots, &readable(&roots));
    }

    let manual = by_hand(&data);
    fs::remove_file(data.join(".blindhunk-store")).unwrap();
    let report = self::report(&env, &repo);
    let marked_again = by_capture(&data);
    expect(
        &report,
        "permissions",
        "store",
        "untrusted",
        true,
        Some(&marked_again),
    );

    let elsewhere = base(&env).join("elsewhere");
    fs::rename(&data, &elsewhere).unwrap();
    symlink(&elsewhere, &data).unwrap();
    let report = self::report(&env, &repo);
    expect(
        &report,
        "permissions",
        "store",
        "untrusted",
        true,
        Some(&manual),
    );
}

/// The manifest with the content of `-shm` files left out: a live reader may mark them.
fn stable(dir: &Path) -> BTreeMap<PathBuf, (String, u32)> {
    let mut all = manifest(dir);
    for (path, entry) in &mut all {
        if path.to_string_lossy().ends_with("-shm") {
            entry.0.clear();
        }
    }
    all
}

#[test]
fn doctor_writes_nothing_and_store_stays_absent() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let plain = base(&env).join("plain");
    copy_fixture("repos/doctor-mixed", &plain);
    write(&env.home.join(".profile"), "x", 0o644);
    let dirs = [
        repo.clone(),
        plain.clone(),
        env.home.clone(),
        env.xdg_config.clone(),
        env.xdg_data.clone(),
        env.xdg_cache.clone(),
    ];
    let seen = || -> Vec<_> { dirs.iter().map(|d| manifest(d)).collect() };
    let index = || {
        fs::metadata(repo.join(".git/index"))
            .unwrap()
            .modified()
            .unwrap()
    };
    let (before, stamp) = (seen(), index());
    for cwd in [&repo, &plain] {
        for args in [&["doctor"][..], &["doctor", "--json"]] {
            assert_eq!(run(&env, cwd, args).status.code(), Some(0));
        }
    }
    assert_eq!(seen(), before);
    assert_eq!(index(), stamp);
    assert!(!env.blindhunk_home.exists(), "doctor made the store");

    // A live writer: the database has a `-wal` and a `-shm`.
    let store = Store::open(&location(&env)).unwrap();
    let writer = store.setup(SetupScope::User).unwrap();
    let wal = env.blindhunk_home.join("data/user/setup.sqlite-wal");
    let shm = env.blindhunk_home.join("data/user/setup.sqlite-shm");
    assert!(wal.exists() && shm.exists());
    let kept = stable(&env.blindhunk_home);
    expect(
        &report(&env, &repo),
        "permissions",
        "store",
        "available",
        true,
        None,
    );
    assert_eq!(stable(&env.blindhunk_home), kept);
    drop(writer);

    // A `-wal` without a `-shm`.
    write(&wal, "", 0o600);
    let kept = manifest(&env.blindhunk_home);
    report(&env, &repo);
    assert_eq!(manifest(&env.blindhunk_home), kept);
    assert_eq!(seen(), before);
}

#[test]
fn missing_git_in_a_repository_says_install_git() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let empty = base(&env).join("nothing");
    fs::create_dir(&empty).unwrap();
    let install = "install git 2.44 or newer";
    for cwd in [repo.clone(), repo.join("packages")] {
        let report = report_with_path(&env, &cwd, empty.to_str().unwrap());
        assert_eq!(report["root"]["kind"], "directory");
        expect(&report, "vcs", "git", "missing", true, Some(install));
        expect(
            &report,
            "baselines",
            "history",
            "unverified",
            false,
            Some(install),
        );
        assert!(!report.to_string().contains("git init"), "{report}");
    }
    // The report goes on as for a directory.
    let report = report_with_path(&env, &repo, empty.to_str().unwrap());
    assert_eq!(
        items(&report, "packages"),
        pairs(&[("packages/a", "available"), ("packages/b", "available")])
    );

    git(&env, &repo, &["config", "core.bare", "true"]);
    let report = self::report(&env, &repo);
    let find = format!(
        "make git find the work tree of {} (core.bare, a damaged .git) or leave .git/, then rerun blindhunk doctor",
        repo.display()
    );
    for (name, id) in [("vcs", "git"), ("baselines", "history")] {
        expect(&report, name, id, "unverified", false, Some(&find));
    }
    assert!(!report.to_string().contains("git init"), "{report}");

    let plain = base(&env).join("plain");
    copy_fixture("repos/doctor-mixed", &plain);
    let report = self::report(&env, &plain);
    let init = format!("run git init in {}", plain.display());
    expect(&report, "vcs", "git", "missing", true, Some(&init));
    assert_eq!(items(&report, "baselines"), pairs(&[]));
    assert_eq!(counts(&report, "manifests"), (3, 3, 0));
}

#[test]
fn what_could_not_be_listed_is_unknown() {
    let env = Env::new();
    let unknown = |report: &Value, id: &str| {
        for name in ["packages", "languages", "manifests"] {
            let item = item(report, name, id);
            assert_eq!(
                (&item["status"], &item["determined"]),
                (&json!("unverified"), &json!(false)),
                "{name}: {item}"
            );
        }
    };

    let repo = doctor_mixed(&env);
    write(&repo.join(".git/index"), "broken", 0o644);
    let broken = report(&env, &repo);
    unknown(&broken, "/incomplete");
    assert_eq!(
        field(&broken, "packages", "/incomplete", "remedy"),
        "fix the git problem named in the detail, then rerun blindhunk doctor"
    );

    // Git leaves out an untracked directory it cannot open; an ignored one is not asked for.
    fs::remove_file(repo.join(".git/index")).unwrap();
    git(&env, &repo, &["reset", "-q"]);
    write(&repo.join(".gitignore"), "cache/\n", 0o644);
    let closed = [repo.join("cache"), repo.join("packages/closed")];
    for dir in &closed {
        write(&dir.join("Cargo.toml"), "", 0o644);
    }
    let guards: Vec<_> = closed.iter().filter_map(|dir| locked(dir)).collect();
    if guards.len() == closed.len() {
        let report = self::report(&env, &repo);
        unknown(&report, "/incomplete");
        assert_eq!(counts(&report, "packages"), (2, 3, 1), "{report}");
        let detail = &item(&report, "packages", "/incomplete")["detail"];
        assert_eq!(*detail, not_seen(1, &closed[1]));
    }
    drop(guards);

    let plain = base(&env).join("plain");
    copy_fixture("repos/doctor-mixed", &plain);
    // Installed dependencies are no members of the repository.
    write(&plain.join("node_modules/dep/package.json"), "{}", 0o644);
    write(&plain.join(".venv/lib/x/pyproject.toml"), "", 0o644);
    // A name from the repository is escaped.
    write(&plain.join("x\u{202e}\n/go.mod"), "", 0o644);
    let report = self::report(&env, &plain);
    assert_eq!(
        items(&report, "packages"),
        pairs(&[
            ("packages/a", "available"),
            ("packages/b", "available"),
            ("x\\u{202e}\\u{a}", "available"),
        ])
    );

    let hidden = plain.join("hidden");
    write(&hidden.join("Cargo.toml"), "", 0o644);
    if let Some(_mode) = locked(&hidden) {
        unknown(&self::report(&env, &plain), "/incomplete");
    }

    let many = base(&env).join("many");
    for i in 0..205 {
        write(&many.join(format!("p{i:03}/package.json")), "{}", 0o644);
    }
    let report = self::report(&env, &many);
    for name in ["packages", "manifests"] {
        assert_eq!(counts(&report, name), (200, 201, 1), "{name}");
        let cut = item(&report, name, "/truncated");
        assert!(cut["detail"].as_str().unwrap().contains('5'), "{cut}");
    }
}

#[test]
fn doctor_refusals_and_errors_name_the_command() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let error = |out: Output, code: &str, exit: i32, remedy: &str| {
        assert_eq!(out.status.code(), Some(exit), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        let body: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(body["error"]["code"], code, "{body}");
        assert_eq!(body["error"]["remedy"], remedy, "{body}");
        body["error"]["message"].as_str().unwrap().to_owned()
    };
    let help = "`blindhunk doctor --help` lists the accepted values and flags";
    for (args, message) in [
        (&["doctor", "--yes", "--json"][..], "add `--fix`"),
        (&["doctor", "--fix=", "--json"], "not an empty one"),
        (&["doctor", "--fix=", "--yes", "--json"], "not an empty one"),
    ] {
        let said = error(run(&env, &repo, args), "invalid_argument", 3, help);
        assert!(said.contains(message), "{args:?}: {said}");
    }

    let mut cmd = command(&env, &repo, &["doctor", "--json"]);
    let full = fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    error(
        cmd.stdout(full).output().unwrap(),
        "io_error",
        3,
        "check that the path named in the message exists and that you can read it, and write it if `blindhunk doctor` changes it, then rerun `blindhunk doctor`",
    );

    let elsewhere = base(&env).join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    git(
        &env,
        &repo,
        &["config", "core.worktree", elsewhere.to_str().unwrap()],
    );
    error(
        run(&env, &repo, &["doctor", "--json"]),
        "git_failed",
        3,
        "fix the git problem named in the message, then rerun `blindhunk doctor`",
    );
}

const NO_BASE: &str = "git fetch origin, or without that remote create main";
const SET_HOME: &str = "set BLINDHUNK_HOME to an absolute directory, then rerun blindhunk doctor";
/// For a store directory that cannot even be looked for.
fn set_or_readable(path: &Path) -> String {
    format!(
        "set BLINDHUNK_HOME to an absolute directory, or make {} readable, then rerun blindhunk doctor",
        path.display()
    )
}

const BARE: &str = "run blindhunk doctor in a work tree of this repository";
const INSTALL_GIT: &str = "install git 2.44 or newer";
const CAPTURE: &[&str] = &["snapshot", "--capture-task-start"];
const REPAIR_USER_STORE: &str = "run `blindhunk install repair --scope user --yes`, which also ends an unfinished install and creates deleted blocks again; only if that fails, ";
const LOST_SETUP: &str = "its approvals and the record of what is installed";
const LOST_HISTORY: &str = "its run history and task starts";
const SKIPPED: &str = "a PATH entry inside a repository was skipped";

/// The remedy for a database that does not read: a copy first, `step` before the file moves.
fn recover(db: &Path, step: &str, lost: &str) -> String {
    let dir = db.parent().unwrap().display();
    let db = db.display();
    format!(
        "close other blindhunk processes and copy {dir} elsewhere, then {step}move {db} with its -wal and -shm aside, which loses {lost}"
    )
}

/// The remedy for an unmarked directory that no capture marks again.
fn by_hand(dir: &Path) -> String {
    format!(
        "close other blindhunk processes, then fix BLINDHUNK_HOME or move {} aside, then rerun blindhunk doctor",
        dir.display()
    )
}

/// The remedy for a data directory that lost its marker alone.
fn by_capture(dir: &Path) -> String {
    format!(
        "close other blindhunk processes and run `blindhunk snapshot --capture-task-start` in a git work tree, which marks the store again; only if blindhunk doctor still names {} after it, fix BLINDHUNK_HOME or move it aside, then rerun blindhunk doctor",
        dir.display()
    )
}

/// Either kind of directory: the capture refuses one that is no git work tree.
fn history_step(id: &str) -> String {
    format!(
        "in the directory of {id}, run `blindhunk snapshot --capture-task-start` if it is a git work tree, else the command that was interrupted there; only if that fails, "
    )
}

fn readable(path: &Path) -> String {
    format!(
        "make {} readable, then rerun blindhunk doctor",
        path.display()
    )
}

fn not_run(what: &str) {
    let _ = writeln!(std::io::stderr(), "NOT-RUN: {what}");
}

/// Restores a mode when dropped, so that a failed assertion leaves nothing closed.
struct Chmod(PathBuf, fs::Permissions);

impl Drop for Chmod {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, self.1.clone());
    }
}

fn chmod(path: &Path, mode: u32) -> Chmod {
    let before = fs::metadata(path).unwrap().permissions();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    Chmod(path.to_owned(), before)
}

/// `path` at mode 0000, or `None` when this user reads it all the same.
fn locked(path: &Path) -> Option<Chmod> {
    let guard = chmod(path, 0o000);
    let open = fs::read_dir(path).is_ok() || (path.is_file() && fs::read(path).is_ok());
    if open {
        not_run("a 0000 path is readable");
        return None;
    }
    Some(guard)
}

fn mkfifo(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `name` is NUL-terminated and alive.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

fn field<'a>(report: &'a Value, name: &str, id: &str, field: &str) -> &'a str {
    item(report, name, id)[field]
        .as_str()
        .unwrap_or_else(|| panic!("no {field}: {}", item(report, name, id)))
}

fn ids(report: &Value, name: &str) -> Vec<String> {
    items(report, name).into_iter().map(|(id, _)| id).collect()
}

/// `run`, failing instead of hanging.
fn finishes(env: &Env, cwd: &Path) -> Value {
    let mut cmd = command(env, cwd, &["doctor", "--json"]);
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = cmd.spawn().unwrap();
    let (send, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || send.send(child.wait_with_output()));
    let out = done.recv_timeout(std::time::Duration::from_secs(60));
    parse(&out.expect("doctor hangs").unwrap())
}

fn store_item(report: &Value) -> &Value {
    item(report, "permissions", "store")
}

fn expect_store(report: &Value, status: &str, path: &Path, remedy: &str) {
    let determined = status != "unverified";
    expect(
        report,
        "permissions",
        "store",
        status,
        determined,
        Some(remedy),
    );
    assert_eq!(store_item(report)["path"], path.to_str().unwrap());
}

/// A store holding the history of `repo`: its history database.
fn history(env: &Env, repo: &Path) -> PathBuf {
    let out = run(env, repo, CAPTURE);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let id = report(env, repo)["root"]["root_id"]
        .as_str()
        .unwrap()
        .to_owned();
    env.blindhunk_home
        .join("data/roots")
        .join(id)
        .join("history.sqlite")
}

fn beside(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// What a killed writer leaves: `"wal"` without its `-shm`, `"garbage"` in both sidecars, or an
/// `"unfinished"` restart of the `-wal`, its new header not yet known to the `-shm`.
fn killed(db: &Path, how: &str) {
    let writer = rusqlite::Connection::open(db).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS z (x); INSERT INTO z VALUES (1)",
        )
        .unwrap();
    let [main, mut wal, mut shm] = ["", "-wal", "-shm"].map(|s| fs::read(beside(db, s)).unwrap());
    drop(writer);
    match how {
        "garbage" => (wal, shm) = (vec![b'x'; 4096], vec![b'x'; 32768]),
        "unfinished" => {
            wal.truncate(32);
            wal[16] ^= 1;
        }
        _ => {}
    }
    for (suffix, bytes) in [("", main), ("-wal", wal), ("-shm", shm)] {
        write(&beside(db, suffix), "", 0o600);
        fs::write(beside(db, suffix), bytes).unwrap();
    }
    if how == "wal" {
        fs::remove_file(beside(db, "-shm")).unwrap();
    }
}

#[test]
fn wrong_modes_are_said_before_any_database_is_opened() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let db = history(&env, &repo);
    for mode in [0o000, 0o200, 0o400, 0o644] {
        let _mode = chmod(&db, mode);
        let report = report(&env, &repo);
        expect_store(&report, "untrusted", &db, FIX_STORE);
        let said = format!("has mode {mode:04o}, not 0600");
        assert_eq!(store_item(&report)["detail"], said);
    }
    killed(&db, "wal");
    let key = env.blindhunk_home.join("data/key");
    let _mode = chmod(&key, 0o644);
    let report = report(&env, &repo);
    expect_store(&report, "untrusted", &key, FIX_STORE);
    assert_eq!(store_item(&report)["reason"], "mode");
}

#[test]
fn the_command_in_the_remedy_heals_the_history() {
    for (how, reason) in [
        ("wal", "wal_without_shm"),
        ("garbage", "unfinished_write"),
        ("unfinished", "unfinished_write"),
    ] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let db = history(&env, &repo);
        killed(&db, how);
        let id = db.parent().unwrap().file_name().unwrap().to_str().unwrap();
        let step = history_step(id);
        let start = std::time::Instant::now();
        let report = report(&env, &repo);
        expect_store(
            &report,
            "unverified",
            &db,
            &recover(&db, &step, LOST_HISTORY),
        );
        assert_eq!(store_item(&report)["reason"], reason, "{how}");
        assert!(
            start.elapsed().as_secs() < 8,
            "{how}: {:?}",
            start.elapsed()
        );
        let out = run(&env, &repo, CAPTURE);
        assert_eq!(out.status.code(), Some(0), "{how}: {out:?}");
        let healed = self::report(&env, &repo);
        expect(&healed, "permissions", "store", "available", true, None);
    }
}

/// No command is named for a cache: a capture never opens it.
const REPAIR_IN: &str = "run `blindhunk cache repair`; only if that fails, ";

/// The key of a result over the one file below `dir`.
fn cache_key(dir: &Path) -> CacheKey {
    let tree = dir.join("keyed");
    write(&tree.join("a.rs"), "fn a() {}\n", 0o644);
    let component = Component {
        kind: "cell".into(),
        version: 1,
        deps: Deps::Declared(vec![Dep::Class {
            class: Class::Source,
            glob: "/**".into(),
        }]),
    };
    let inputs = KeyInputs {
        runner_version: "runner 1".into(),
        analyzer_version: "analyzer 1".into(),
        command_template: "run".into(),
        env_fingerprint: "e".repeat(64),
        policy: "p".repeat(64),
        requirements: "r".repeat(64),
        seed: 7,
        coverage_mapping: "none".into(),
        variant_binding: vec![],
    };
    let snapshot = resolve(&tree, &Selection::Directory, None).unwrap();
    cache::key(&component, &inputs, &snapshot).unwrap()
}

#[test]
fn the_command_in_the_remedy_heals_a_cache() {
    for (how, reason) in [
        ("wal", "wal_without_shm"),
        ("unfinished", "unfinished_write"),
    ] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let history = history(&env, &repo);
        let id = history.parent().unwrap().file_name().unwrap();
        let id = id.to_str().unwrap();
        let store = Store::open(&location(&env)).unwrap();
        let mut cache = Cache::open(&store, id, "fixture", &repo).unwrap();
        let key = cache_key(&base(&env));
        cache
            .put(&key, "BH-WT-0123456789abcdef", "RUN-1", b"payload")
            .unwrap();
        let db = env.blindhunk_home.join("cache/roots").join(id);
        let db = db.join("cache.sqlite");
        if how == "wal" {
            // The entry is only in the `-wal` while its writer lives.
            let [main, wal] = ["", "-wal"].map(|s| fs::read(beside(&db, s)).unwrap());
            assert!(!main.windows(7).any(|held| held == b"payload"));
            drop(cache);
            write(&beside(&db, "-wal"), "", 0o600);
            fs::write(beside(&db, "-wal"), wal).unwrap();
            fs::write(&db, main).unwrap();
        } else {
            // A writer restarts the `-wal` only after all of it is in the database.
            drop(cache);
            killed(&db, how);
        }
        let report = report(&env, &repo);
        let remedy = recover(&db, REPAIR_IN, "cached results");
        expect_store(&report, "unverified", &db, &remedy);
        assert_eq!(store_item(&report)["reason"], reason, "{how}");
        // From outside the repository: the command repairs every cache.
        let out = run(&env, &base(&env), &["cache", "repair"]);
        assert_eq!(out.status.code(), Some(0), "{how}: {out:?}");
        let healed = self::report(&env, &repo);
        expect(&healed, "permissions", "store", "available", true, None);
        let cache = Cache::open(&store, id, "fixture", &repo).unwrap();
        let found = cache.lookup(&key).unwrap();
        assert!(
            matches!(found, Lookup::Hit { .. }),
            "{how}: the entry is gone"
        );
    }
}

#[test]
fn an_unreadable_cache_asks_for_a_copy_first() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let history = history(&env, &repo);
    let roots = env.blindhunk_home.join("cache/roots");
    let dir = roots.join(history.parent().unwrap().file_name().unwrap());
    write(&dir.join("cache.sqlite"), "not a database, and long", 0o600);
    let _mode = chmod(&dir, 0o700);
    expect_store(
        &report(&env, &repo),
        "unverified",
        &dir.join("cache.sqlite"),
        &recover(&dir.join("cache.sqlite"), REPAIR_IN, "cached results"),
    );
}

#[test]
fn a_marker_or_store_directory_that_cannot_be_read_is_unverified() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    drop(Store::open(&location(&env)).unwrap());
    let Location { data, cache } = location(&env);
    let marker = data.join(".blindhunk-store");
    for (path, mode, named) in [
        (&data, 0o000, &data),
        (&data, 0o600, &data),
        (&marker, 0o000, &marker),
        (&cache, 0o000, &cache),
    ] {
        let _mode = chmod(path, mode);
        if fs::read(&marker).is_ok() && fs::read_dir(&cache).is_ok() {
            return not_run("a closed path is readable");
        }
        let remedy = if mode == 0o600 {
            format!(
                "make {} searchable (`chmod u+x`), then rerun blindhunk doctor",
                named.display()
            )
        } else {
            readable(named)
        };
        expect_store(&report(&env, &repo), "unverified", named, &remedy);
    }

    let held = data.join("roots/BH-ROOT-0123456789abcdef");
    fs::create_dir(&held).unwrap();
    if let Some(_mode) = locked(&held) {
        expect_store(&report(&env, &repo), "unverified", &held, &readable(&held));
    }

    // What was seen to be wrong comes before what could not be seen.
    fs::remove_file(cache.join(".blindhunk-store")).unwrap();
    write(&cache.join("kept"), "", 0o600);
    let _mode = chmod(&marker, 0o000);
    let report = report(&env, &repo);
    assert_eq!(store_item(&report)["status"], "untrusted", "{report}");
    assert_eq!(store_item(&report)["path"], cache.to_str().unwrap());
}

#[test]
fn no_store_state_and_no_unset_variable_ends_the_report() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&repo.join("runners.toml"), "", 0o644);
    let json = |set: &dyn Fn(&mut std::process::Command)| {
        let mut cmd = command(&env, &repo, &["doctor", "--json"]);
        set(&mut cmd);
        parse(&cmd.output().unwrap())
    };
    let relative = json(&|cmd| {
        cmd.env("BLINDHUNK_HOME", "relative");
    });
    let unset = json(&|cmd| {
        for name in [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "BLINDHUNK_HOME",
        ] {
            cmd.env_remove(name);
        }
    });
    for (report, said) in [(&relative, "absolute path"), (&unset, "set BLINDHUNK_HOME")] {
        for (name, id) in [("permissions", "store"), ("runners", "user-runners.toml")] {
            expect(report, name, id, "unverified", false, Some(SET_HOME));
            let detail = field(report, name, id, "detail");
            assert!(detail.contains(said), "{detail}");
        }
        assert_eq!(
            field(report, "runners", "runners.toml", "remedy"),
            "set BLINDHUNK_HOME to an absolute directory, then move it to config/runners.toml below it"
        );
    }

    let file = base(&env).join("file");
    write(&file, "", 0o644);
    let report = json(&|cmd| {
        cmd.env("BLINDHUNK_HOME", &file);
    });
    let data = file.join("data");
    expect_store(&report, "unverified", &data, &set_or_readable(&data));

    let report = json(&|cmd| {
        cmd.env_remove("BLINDHUNK_HOME")
            .env("XDG_CACHE_HOME", &file);
    });
    let cache = file.join("blindhunk");
    expect_store(&report, "unverified", &cache, &set_or_readable(&cache));
}

/// The remedy of a database that is the link `link` to `target`.
fn moved_link(target: &Path, link: &Path) -> String {
    let dir = target.parent().unwrap().display();
    let (from, to) = (target.display(), link.display());
    format!(
        "close other blindhunk processes and copy {dir} elsewhere, then move {from} in place of the link {to}, and {from}-wal and {from}-shm, where they are, to {to}-wal and {to}-shm, then rerun blindhunk doctor"
    )
}

/// The same when something already lies under those names beside the link.
fn moved_over(target: &Path, link: &Path) -> String {
    let dir = target.parent().unwrap().display();
    let held = link.parent().unwrap().display();
    let (from, to) = (target.display(), link.display());
    format!(
        "close other blindhunk processes and copy {dir} and {held} elsewhere, then move {to}-wal and {to}-shm, where they are, aside, then move {from} in place of the link {to}, and {from}-wal and {from}-shm, where they are, to {to}-wal and {to}-shm, then rerun blindhunk doctor"
    )
}

#[test]
fn a_store_that_no_command_can_use_is_not_available() {
    let elsewhere = tempfile::tempdir().unwrap();
    let cases: [(&str, &str); 11] = [
        ("data/key", "short"),
        ("data/key", "long"),
        ("data/key", "link"),
        ("data/roots", "link"),
        ("data/roots/ID", "link"),
        ("data/roots/ID/history.sqlite", "link"),
        ("data/roots/ID/history.sqlite", "dir"),
        ("data/roots/ID/history.sqlite", "fifo"),
        ("data/roots/ID/history.sqlite-wal", "dangling"),
        ("data/user", "file"),
        ("cache/roots", "file"),
    ];
    let mut wrong = Vec::new();
    for (n, (name, how)) in cases.into_iter().enumerate() {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let db = history(&env, &repo);
        let id = db.parent().unwrap().file_name().unwrap().to_str().unwrap();
        let path = env.blindhunk_home.join(name.replace("ID", id));
        let moved = elsewhere.path().join(n.to_string());
        if how == "link" {
            fs::rename(&path, &moved).unwrap();
        } else if path.is_dir() {
            fs::remove_dir_all(&path).unwrap();
        } else if path.exists() {
            fs::remove_file(&path).unwrap();
        }
        match how {
            "short" => write(&path, "short", 0o600),
            "long" => write(&path, &"k".repeat(33), 0o600),
            "file" => write(&path, "", 0o600),
            "link" => symlink(&moved, &path).unwrap(),
            "dangling" => symlink("nowhere", &path).unwrap(),
            "fifo" => mkfifo(&path),
            _ => {
                fs::create_dir(&path).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        let shown = path.display();
        let remedy = match how {
            "short" | "long" => format!(
                "restore the 32-byte key at {shown} from a copy, or move it aside and run `blindhunk snapshot --capture-task-start`; cached results made with the old key are then not reused"
            ),
            "dangling" => format!("move {shown} aside, then rerun blindhunk doctor"),
            "link" if name.ends_with(".sqlite") => {
                moved_link(&moved.canonicalize().unwrap(), &path)
            }
            "link" => format!(
                "replace the link {shown} with what it leads to, then rerun blindhunk doctor"
            ),
            _ => format!("move {shown} aside, then rerun blindhunk doctor"),
        };
        let (reason, detail) = match how {
            "short" | "long" => ("key", Some("is not a 32-byte key")),
            "link" | "dangling" => ("symlink", None),
            _ => ("wrong_type", None),
        };
        let report = report(&env, &repo);
        let at = store_item(&report);
        let seen = (&at["status"], &at["path"], &at["remedy"], &at["reason"]);
        let wanted = (
            &json!("untrusted"),
            &json!(path.to_str()),
            &json!(remedy),
            &json!(reason),
        );
        if seen != wanted || detail.is_some_and(|d| at["detail"] != d) {
            wrong.push(format!("{name} {how}: {at}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    for name in ["cache", "data/key"] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        history(&env, &repo);
        let path = env.blindhunk_home.join(name);
        if path.is_dir() {
            fs::remove_dir_all(&path).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
        let report = report(&env, &repo);
        expect(
            &report,
            "permissions",
            "store",
            "missing",
            true,
            Some(FIX_STORE),
        );
    }
}

#[test]
fn every_wrong_entry_of_the_store_is_named() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    drop(Store::open(&location(&env)).unwrap());
    let data = env.blindhunk_home.join("data");
    let (user, roots) = (data.join("user"), env.blindhunk_home.join("cache/roots"));
    let _ = fs::remove_dir(&user);
    fs::remove_dir(&roots).unwrap();
    write(&user, "", 0o600);
    write(&roots, "", 0o600);
    let report = report(&env, &repo);
    assert_eq!(
        field(&report, "permissions", "store", "detail"),
        format!(
            "a link or of another type: {}, {}",
            user.display(),
            roots.display()
        )
    );
}

/// A depth-1 clone of a `doctor-mixed` with two commits.
fn shallow_clone(env: &Env) -> PathBuf {
    let repo = doctor_mixed(env);
    write(&repo.join("second"), "2", 0o644);
    git(env, &repo, &["add", "second"]);
    git(env, &repo, &["commit", "-q", "-m", "second"]);
    let shallow = base(env).join("shallow");
    let url = format!("file://{}", repo.display());
    let target = shallow.to_str().unwrap();
    git(
        env,
        &base(env),
        &["clone", "-q", "--depth", "1", &url, target],
    );
    shallow
}

/// The symref stays when its target is gone, as after a rename of the remote's default branch.
#[test]
fn a_dangling_origin_head_is_set_again_from_the_remote() {
    let env = Env::new();
    let repo = shallow_clone(&env);
    let head = "refs/remotes/origin/HEAD";
    git(
        &env,
        &repo,
        &["symbolic-ref", head, "refs/remotes/origin/gone"],
    );
    let report = report(&env, &repo);
    let at = "origin/HEAD";
    let file = repo.join(".git/refs/remotes/origin/HEAD");
    let remedy = set_head(&file);
    expect(&report, "baselines", at, "unverified", false, Some(&remedy));
    expect(&report, "baselines", "origin/main", "available", true, None);
    git(&env, &repo, &["fetch", "-q", "origin"]);
    git(&env, &repo, &["remote", "set-head", "origin", "--auto"]);
    let healed = self::report(&env, &repo);
    expect(&healed, "baselines", at, "available", true, None);

    // git cannot lock these: the file goes first.
    for broken in ["junk", "closed"] {
        fs::remove_file(&file).unwrap();
        fs::write(&file, "junk\n").unwrap();
        let guard = if broken == "closed" {
            locked(&file)
        } else {
            None
        };
        let report = self::report(&env, &repo);
        expect(&report, "baselines", at, "unverified", false, Some(&remedy));
        let set = try_git(&env, &repo, &["remote", "set-head", "origin", "--auto"]);
        assert!(!set, "{broken}");
        fs::remove_file(&file).unwrap();
        drop(guard);
        git(&env, &repo, &["fetch", "-q", "origin"]);
        git(&env, &repo, &["remote", "set-head", "origin", "--auto"]);
        let healed = self::report(&env, &repo);
        expect(&healed, "baselines", at, "available", true, None);
    }
}

/// The remote renamed its default and the old ref was pruned without a fetch.
#[test]
fn origin_head_after_a_prune_without_a_fetch_is_healed_by_fetching_first() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let clone = cloned(&env, &repo);
    git(&env, &repo, &["branch", "-m", "main", "trunk"]);
    git(&env, &clone, &["remote", "prune", "origin"]);
    let report = report(&env, &clone);
    let file = clone.join(".git/refs/remotes/origin/HEAD");
    let remedy = set_head(&file);
    let at = "origin/HEAD";
    expect(&report, "baselines", at, "unverified", false, Some(&remedy));
    git(&env, &clone, &["fetch", "-q", "origin"]);
    git(&env, &clone, &["remote", "set-head", "origin", "--auto"]);
    let healed = self::report(&env, &clone);
    expect(&healed, "baselines", at, "available", true, None);
}

fn set_head(file: &Path) -> String {
    format!(
        "run `git fetch origin`, then `git remote set-head origin --auto`; if git cannot lock the ref, delete {} first, then rerun blindhunk doctor",
        file.display()
    )
}

/// Whether `git` succeeded, for a step of a remedy that may not.
fn try_git(env: &Env, cwd: &Path, args: &[&str]) -> bool {
    let mut cmd = std::process::Command::new(env.bin.join("git"));
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.vars())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    cmd.output().unwrap().status.success()
}

/// A full clone of `repo`.
fn cloned(env: &Env, repo: &Path) -> PathBuf {
    let clone = base(env).join("clone");
    let from = repo.to_str().unwrap();
    git(
        env,
        &base(env),
        &["clone", "-q", from, clone.to_str().unwrap()],
    );
    clone
}

fn no_object(repo: &Path, base: &str) -> String {
    let objects = repo.join(".git/objects");
    let repair = if base.starts_with("origin/") {
        format!(
            "run `git update-ref -d refs/remotes/{base}` and, once every local branch has its commit, `git fetch origin`"
        )
    } else {
        format!("run `git update-ref refs/heads/{base} <commit>`")
    };
    format!(
        "make {} readable; if the object is missing, {repair}, then rerun blindhunk doctor",
        objects.display()
    )
}

/// git still resolves the name to an ID, from `packed-refs`: the ref is there.
#[test]
fn a_packed_ref_whose_object_git_cannot_give_is_unverified() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let clone = cloned(&env, &repo);
    git(&env, &clone, &["pack-refs", "--all"]);
    git(&env, &clone, &["repack", "-adq"]);
    let bases = ["origin/HEAD", "origin/main", "main"];
    let unverified = |report: &Value| {
        for base in bases {
            let remedy = no_object(&clone, base);
            expect(
                report,
                "baselines",
                base,
                "unverified",
                false,
                Some(&remedy),
            );
        }
    };
    let available = |report: &Value| {
        for base in bases {
            expect(report, "baselines", base, "available", true, None);
        }
    };
    if let Some(guard) = locked(&clone.join(".git/objects/pack")) {
        unverified(&report(&env, &clone));
        drop(guard);
        available(&report(&env, &clone));
    }

    let commit = git(&env, &clone, &["rev-parse", "HEAD"]);
    let packed = clone.join(".git/packed-refs");
    let refs = fs::read_to_string(&packed).unwrap();
    fs::write(&packed, refs.replace(commit.trim(), &"1".repeat(40))).unwrap();
    unverified(&report(&env, &clone));
    // As a reader would, ref by ref; a fetch refuses until the local branch is whole.
    git(
        &env,
        &clone,
        &["update-ref", "-d", "refs/remotes/origin/main"],
    );
    assert!(!try_git(&env, &clone, &["fetch", "-q", "origin"]));
    git(
        &env,
        &clone,
        &["update-ref", "refs/heads/main", commit.trim()],
    );
    git(&env, &clone, &["fetch", "-q", "origin"]);
    available(&report(&env, &clone));
}

/// git says nothing of a reftable it cannot read; only `symbolic-ref HEAD` fails.
#[test]
fn a_reftable_that_git_cannot_read_is_unverified() {
    let env = Env::new();
    let reftable = |name: &str, branch: &str| {
        let repo = base(&env).join(name);
        fs::create_dir(&repo).unwrap();
        let init = ["init", "-q", "--ref-format=reftable", "-b", branch];
        if !try_git(&env, &repo, &init) {
            not_run("this git has no reftable");
            return None;
        }
        git(&env, &repo, &["commit", "-q", "--allow-empty", "-m", "i"]);
        Some(repo)
    };
    let (Some(repo), Some(other)) = (reftable("tables", "main"), reftable("other", "work")) else {
        return;
    };
    let tables = repo.join(".git/reftable");
    if let Some(guard) = locked(&tables) {
        let report = report(&env, &repo);
        let remedy = readable(&tables);
        expect(
            &report,
            "baselines",
            "base",
            "unverified",
            false,
            Some(&remedy),
        );
        assert_eq!(ids(&report, "baselines"), ["history", "base"]);
        drop(guard);
        let healed = self::report(&env, &repo);
        expect(&healed, "baselines", "main", "available", true, None);
    }
    // A broken HEAD says nothing of a reftable where there is none.
    let files = base(&env).join("files");
    fs::create_dir(&files).unwrap();
    git(&env, &files, &["init", "-q", "-b", "dev"]);
    git(&env, &files, &["commit", "-q", "--allow-empty", "-m", "i"]);
    write(&files.join(".git/refs/heads/dev"), "junk\n", 0o644);
    let report = self::report(&env, &files);
    expect(&report, "baselines", "base", "missing", true, Some(NO_BASE));

    // Refs that git reads and that hold none of the names are missing, HEAD detached or not.
    for detach in [false, true] {
        if detach {
            git(&env, &other, &["checkout", "-q", "--detach"]);
        }
        let report = self::report(&env, &other);
        expect(&report, "baselines", "base", "missing", true, Some(NO_BASE));
    }

    // A symref whose target is gone has no file here to find.
    let head = "refs/remotes/origin/HEAD";
    let gone = ["symbolic-ref", head, "refs/remotes/origin/gone"];
    git(&env, &other, &gone);
    let report = self::report(&env, &other);
    let remedy = set_head(&other.join(".git").join(head));
    let at = "origin/HEAD";
    expect(&report, "baselines", at, "unverified", false, Some(&remedy));
    assert_eq!(ids(&report, "baselines"), ["history", at]);
}

/// A capture: the ID of its task start.
fn captured(env: &Env, repo: &Path) -> String {
    let out = run(env, repo, &["snapshot", "--capture-task-start", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let captured: Value = serde_json::from_slice(&out.stdout).unwrap();
    captured["selection"]["task_start_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn holds(file: &Path, id: &str) -> bool {
    let bytes = fs::read(file).unwrap();
    bytes.windows(id.len()).any(|held| held == id.as_bytes())
}

/// A capture that leaves its task start only in the `-wal` of `db`, as when it is killed after its
/// commit.
fn held_in_wal(env: &Env, repo: &Path, db: &Path) -> String {
    // A reader that stays open keeps the capture from writing its `-wal` back.
    let reader = rusqlite::Connection::open(db).unwrap();
    let count = |sql: &str| reader.query_row(sql, [], |r| r.get::<_, i64>(0));
    count("SELECT count(*) FROM task_starts").unwrap();
    let start = captured(env, repo);
    let wal = beside(db, "-wal");
    assert!(!holds(db, &start) && holds(&wal, &start));
    let [main, wal] = [db, &wal].map(|file| fs::read(file).unwrap());
    drop(reader);
    fs::write(db, main).unwrap();
    write(&beside(db, "-wal"), "", 0o600);
    fs::write(beside(db, "-wal"), wal).unwrap();
    start
}

/// What lies beside the link holds commits that the database moved there would replay or lose.
#[test]
fn what_lies_beside_a_database_link_is_kept_and_moved_aside_first() {
    for target_has_wal in [true, false] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let db = history(&env, &repo);
        let first = captured(&env, &repo);
        let lost = held_in_wal(&env, &repo, &db);
        let other = base(&env).join("other");
        fs::create_dir(&other).unwrap();
        let target = other.join("h.sqlite");
        fs::rename(&db, &target).unwrap();
        symlink(&target, &db).unwrap();
        let last = if target_has_wal {
            held_in_wal(&env, &repo, &target)
        } else {
            captured(&env, &repo)
        };
        assert_eq!(beside(&target, "-wal").exists(), target_has_wal);

        let report = report(&env, &repo);
        expect_store(&report, "untrusted", &db, &moved_over(&target, &db));
        // As a reader would: the copies, then what lies there aside, then the three.
        let [kept, aside] = ["kept", "aside"].map(|name| base(&env).join(name));
        fs::create_dir(&aside).unwrap();
        for (n, dir) in [db.parent().unwrap(), &other].into_iter().enumerate() {
            let copy = kept.join(n.to_string());
            fs::create_dir_all(&copy).unwrap();
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_file() {
                    fs::copy(entry.path(), copy.join(entry.file_name())).unwrap();
                }
            }
        }
        for suffix in ["-wal", "-shm"] {
            let there = beside(&db, suffix);
            if there.exists() {
                fs::rename(&there, aside.join(there.file_name().unwrap())).unwrap();
            }
        }
        for suffix in ["", "-wal", "-shm"] {
            let from = beside(&target, suffix);
            if from.exists() {
                fs::rename(from, beside(&db, suffix)).unwrap();
            }
        }
        for start in [&first, &last] {
            let out = run(&env, &repo, &["snapshot", "--task-start", start]);
            assert_eq!(out.status.code(), Some(0), "{target_has_wal} {out:?}");
        }
        assert!(holds(&aside.join("history.sqlite-wal"), &lost));
        assert!(holds(&kept.join("0/history.sqlite-wal"), &lost));
        let healed = self::report(&env, &repo);
        expect(&healed, "permissions", "store", "available", true, None);
    }
}

/// SQLite would roll a journal that lies beside the link into the database that takes its place.
#[test]
fn a_journal_beside_a_database_link_is_moved_aside_too() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let db = history(&env, &repo);
    let other = base(&env).join("other");
    fs::create_dir(&other).unwrap();
    let target = other.join("h.sqlite");
    fs::rename(&db, &target).unwrap();
    symlink(&target, &db).unwrap();
    write(&beside(&db, "-journal"), "x", 0o600);
    let at = db.display();
    let three = format!("{at}-wal, {at}-shm and {at}-journal");
    let two = format!("move {at}-wal and {at}-shm, where they are, aside");
    let remedy =
        moved_over(&target, &db).replacen(&two, &format!("move {three}, where they are, aside"), 1);
    expect_store(&report(&env, &repo), "untrusted", &db, &remedy);

    fs::remove_file(&db).unwrap();
    symlink("nowhere", &db).unwrap();
    let remedy = format!(
        "close other blindhunk processes, then move {three}, where they are, and the link {at} aside, then rerun blindhunk doctor"
    );
    expect_store(&report(&env, &repo), "untrusted", &db, &remedy);
}

/// A capture makes a new database where the link was, and SQLite deletes a `-wal` it finds there.
#[test]
fn what_lies_beside_a_dead_database_link_is_moved_aside_with_it() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let db = history(&env, &repo);
    let lost = held_in_wal(&env, &repo, &db);
    fs::rename(&db, base(&env).join("unmounted")).unwrap();
    symlink("nowhere", &db).unwrap();
    let report = report(&env, &repo);
    let at = db.display();
    let remedy = format!(
        "close other blindhunk processes, then move {at}-wal and {at}-shm, where they are, and the link {at} aside, then rerun blindhunk doctor"
    );
    expect_store(&report, "untrusted", &db, &remedy);
    let aside = base(&env).join("aside");
    fs::create_dir(&aside).unwrap();
    for suffix in ["-wal", "-shm", ""] {
        let there = beside(&db, suffix);
        if there.symlink_metadata().is_ok() {
            fs::rename(&there, aside.join(there.file_name().unwrap())).unwrap();
        }
    }
    captured(&env, &repo);
    assert!(holds(&aside.join("history.sqlite-wal"), &lost));
    let healed = self::report(&env, &repo);
    expect(&healed, "permissions", "store", "available", true, None);
}

/// Only a link that leads nowhere is moved: any other may lead to a whole history.
#[test]
fn a_database_link_is_moved_aside_only_when_it_leads_nowhere() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let db = history(&env, &repo);
    let closed = base(&env).join("closed");
    fs::create_dir(&closed).unwrap();
    fs::rename(&db, closed.join("h.sqlite")).unwrap();
    let at = db.display();
    let replace =
        format!("replace the link {at} with what it leads to, then rerun blindhunk doctor");
    let aside = format!("move {at} aside, then rerun blindhunk doctor");
    for (target, remedy) in [(&closed, replace), (&db, aside)] {
        symlink(target, &db).unwrap();
        let report = report(&env, &repo);
        expect_store(&report, "untrusted", &db, &remedy);
        fs::remove_file(&db).unwrap();
    }
    symlink(closed.join("h.sqlite"), &db).unwrap();
    // A `-shm` alone beside the link is in the way as much as a `-wal`.
    write(&beside(&db, "-shm"), "", 0o600);
    let report = self::report(&env, &repo);
    expect_store(
        &report,
        "untrusted",
        &db,
        &moved_over(&closed.join("h.sqlite"), &db),
    );
    fs::remove_file(beside(&db, "-shm")).unwrap();
    let guard = chmod(&closed, 0o000);
    if fs::read_dir(&closed).is_ok() {
        return not_run("a 0000 path is readable");
    }
    let report = self::report(&env, &repo);
    let remedy = format!("make what the link {at} leads to readable, then rerun blindhunk doctor");
    expect_store(&report, "untrusted", &db, &remedy);
    drop(guard);
}

/// An exclusive writer keeps no `-shm`, so it cannot be told from a killed one.
#[test]
fn a_database_held_without_a_shm_is_asked_to_close_the_process_first() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let db = history(&env, &repo);
    let holder = rusqlite::Connection::open(&db).unwrap();
    holder
        .execute_batch(
            "PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=WAL; \
             CREATE TABLE IF NOT EXISTS z (x); INSERT INTO z VALUES (1)",
        )
        .unwrap();
    assert!(beside(&db, "-wal").exists() && !beside(&db, "-shm").exists());
    let report = finishes(&env, &repo);
    let id = db.parent().unwrap().file_name().unwrap().to_str().unwrap();
    let remedy = recover(&db, &history_step(id), LOST_HISTORY);
    expect_store(&report, "unverified", &db, &remedy);
    assert_eq!(store_item(&report)["reason"], "wal_without_shm");
    drop(holder);
}

/// Nothing writes a journal through a link: the `-wal` beside it is the moved database's own.
#[test]
fn the_log_beside_a_journal_link_stays_with_it() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let db = history(&env, &repo).with_file_name("setup.sqlite");
    let install = run(&env, &repo, &["install", "--host", "agents-md", "--yes"]);
    assert_eq!(install.status.code(), Some(0), "{install:?}");
    let other = base(&env).join("other");
    fs::create_dir(&other).unwrap();
    let target = other.join("j.sqlite");
    fs::rename(&db, &target).unwrap();
    symlink(&target, &db).unwrap();
    write(&beside(&db, "-wal"), "", 0o600);
    let held = db.parent().unwrap().display();
    let (dir, from, at) = (other.display(), target.display(), db.display());
    let remedy = format!(
        "close other blindhunk processes and copy {dir} and {held} elsewhere, then move {from} in place of the link {at} and leave {at}-wal and {at}-shm where they are; only if the database cannot be read with them, run `blindhunk install repair --yes`, and only if that fails too, go back to the copies and move those two aside first, then rerun blindhunk doctor"
    );
    expect_store(&report(&env, &repo), "untrusted", &db, &remedy);
    // A rollback journal beside the link is not the moved database's.
    write(&beside(&db, "-journal"), "x", 0o600);
    let step = format!("elsewhere, then move {at}-journal aside, then move {from} in place");
    let remedy = remedy.replacen(&format!("elsewhere, then move {from} in place"), &step, 1);
    expect_store(&report(&env, &repo), "untrusted", &db, &remedy);
}

/// The `-wal` and `-shm` of a database that is a link lie beside its target.
#[test]
fn a_database_link_is_replaced_together_with_its_wal() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let db = history(&env, &repo);
    let other = base(&env).join("other");
    fs::create_dir(&other).unwrap();
    let target = other.join("h.sqlite");
    fs::rename(&db, &target).unwrap();
    symlink(&target, &db).unwrap();
    let start = &held_in_wal(&env, &repo, &target);

    let report = report(&env, &repo);
    expect_store(&report, "untrusted", &db, &moved_link(&target, &db));
    // As a reader would: a copy, then the three.
    let copy = base(&env).join("copy");
    fs::create_dir(&copy).unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let from = beside(&target, suffix);
        if from.exists() {
            fs::copy(&from, copy.join(from.file_name().unwrap())).unwrap();
            fs::rename(from, beside(&db, suffix)).unwrap();
        }
    }
    let out = run(&env, &repo, &["snapshot", "--task-start", start]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let healed = self::report(&env, &repo);
    expect(&healed, "permissions", "store", "available", true, None);

    // A link that leads nowhere is only moved aside.
    let wal = beside(&db, "-wal");
    let _ = fs::remove_file(&wal);
    symlink("nowhere", &wal).unwrap();
    let report = self::report(&env, &repo);
    let aside = format!("move {} aside, then rerun blindhunk doctor", wal.display());
    expect_store(&report, "untrusted", &wal, &aside);
    fs::rename(&wal, base(&env).join("aside")).unwrap();
    let healed = self::report(&env, &repo);
    expect(&healed, "permissions", "store", "available", true, None);
}

#[test]
fn the_history_of_a_directory_root_heals_by_the_command_that_was_interrupted() {
    let env = Env::new();
    let plain = base(&env).join("plain");
    copy_fixture("retry/native", &plain);
    let demo = || {
        let args = ["demo", "--runtime", "native", "--fixture-dir", "."];
        let out = run(&env, &plain, &args);
        assert!(matches!(out.status.code(), Some(0 | 1)), "{out:?}");
    };
    demo();
    let id = report(&env, &plain)["root"]["root_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let db = env.blindhunk_home.join("data/roots").join(&id);
    let db = db.join("history.sqlite");
    let runs = || {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let count = "SELECT count(*) FROM runs";
        conn.query_row(count, [], |r| r.get::<_, i64>(0)).unwrap()
    };
    let before = runs();
    assert!(before > 0);
    killed(&db, "wal");

    let report = report(&env, &plain);
    let remedy = recover(&db, &history_step(&id), LOST_HISTORY);
    expect_store(&report, "unverified", &db, &remedy);
    assert_ne!(run(&env, &plain, CAPTURE).status.code(), Some(0));
    demo();
    let healed = self::report(&env, &plain);
    expect(&healed, "permissions", "store", "available", true, None);
    assert_eq!(runs(), before + 1, "a run is gone");
}

#[test]
fn a_database_that_another_process_holds_is_busy_not_damaged() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let db = history(&env, &repo);
    let holder = rusqlite::Connection::open(&db).unwrap();
    holder
        .execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS z (x); \
             PRAGMA locking_mode=EXCLUSIVE; INSERT INTO z VALUES (1)",
        )
        .unwrap();
    let report = finishes(&env, &repo);
    let remedy = "close other blindhunk processes, then rerun blindhunk doctor";
    expect_store(&report, "unverified", &db, remedy);
    assert_eq!(store_item(&report)["reason"], "busy");
    drop(holder);
    let healed = self::report(&env, &repo);
    expect(&healed, "permissions", "store", "available", true, None);
}

/// `refs/heads/main` is then a directory: no ref of that name, and nothing unread.
#[test]
fn a_branch_below_a_base_name_is_no_base() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    git(&env, &repo, &["branch", "-m", "main", "main/topic"]);
    let report = report(&env, &repo);
    assert_eq!(ids(&report, "baselines"), ["history", "origin/main"]);
}

/// Without its key or its `roots` the directory holds no store, and a capture marks no cache
/// that lost its marker alone: nothing is left for a capture to mark again.
#[test]
fn a_directory_that_holds_no_store_is_not_marked_by_a_capture() {
    for case in ["no key", "short key", "no roots", "roots file", "cache"] {
        let env = Env::new();
        let repo = doctor_mixed(&env);
        let data = env.blindhunk_home.join("data");
        let dir = env
            .blindhunk_home
            .join(if case == "cache" { "cache" } else { "data" });
        if case == "no key" {
            write(&data.join("roots/kept"), "", 0o600);
        } else {
            history(&env, &repo);
            // A capture makes no cache; opening the store does, and an empty one is none.
            Store::open(&location(&env)).unwrap();
            if case == "cache" {
                write(&dir.join("roots/kept"), "", 0o600);
            }
            fs::remove_file(dir.join(".blindhunk-store")).unwrap();
        }
        match case {
            "short key" => fs::write(data.join("key"), "short").unwrap(),
            "no roots" | "roots file" => {
                fs::rename(data.join("roots"), base(&env).join("away")).unwrap();
                if case == "roots file" {
                    write(&data.join("roots"), "", 0o600);
                }
            }
            _ => {}
        }
        let report = report(&env, &repo);
        expect_store(&report, "untrusted", &dir, &by_hand(&dir));
    }
}

#[test]
fn a_tracked_path_through_a_link_does_not_count() {
    let env = Env::new();
    let repo = base(&env).join("linked");
    fs::create_dir(&repo).unwrap();
    git(&env, &repo, &["init", "-q"]);
    let names = [
        "p/package.json",
        "q/package.json",
        "r/s/Cargo.toml",
        "a/p/package.json",
        "a/q/package.json",
    ];
    for name in names {
        write(&repo.join(name), "", 0o644);
    }
    git(&env, &repo, &["add", "-A"]);
    git(&env, &repo, &["commit", "-q", "-m", "i"]);
    let outside = base(&env).join("outside");
    write(&outside.join("s/Cargo.toml"), "", 0o644);
    fs::remove_dir_all(repo.join("p")).unwrap();
    symlink("q", repo.join("p")).unwrap();
    fs::remove_dir_all(repo.join("a/p")).unwrap();
    symlink("q", repo.join("a/p")).unwrap();
    fs::remove_dir_all(repo.join("r")).unwrap();
    symlink(&outside, repo.join("r")).unwrap();
    let report = report(&env, &repo);
    assert_eq!(ids(&report, "packages"), ["a/q", "q"]);
    let manifests = ["a/q/package.json", "q/package.json"];
    assert_eq!(ids(&report, "manifests"), manifests);
}

/// Nobody but this user's own bits count, whatever the others may do.
#[test]
fn a_program_this_user_cannot_execute_is_not_available() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let node = env.bin.join("node");
    write(&node, "#!/bin/sh\n", 0o011);
    let name = std::ffi::CString::new(node.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `name` is NUL-terminated and alive.
    if unsafe { libc::access(name.as_ptr(), libc::X_OK) } == 0 {
        return not_run("this user may execute a 0011 file");
    }
    let toml = format!(
        "schema_version = 1\n[[runner]]\nid = \"others\"\nprogram = \"{}\"\nremedy = \"x\"\n",
        node.display()
    );
    write(
        &env.blindhunk_home.join("config/runners.toml"),
        &toml,
        0o600,
    );
    let report = report(&env, &repo);
    assert_eq!(item(&report, "runners", "node")["status"], "missing");
    expect(
        &report,
        "runners",
        "mapping:others",
        "missing",
        true,
        Some("x"),
    );
}

/// The marker is all that is lost: the next capture writes it again.
#[test]
fn a_data_directory_that_lost_its_marker_is_marked_again_by_a_capture() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    history(&env, &repo);
    let data = env.blindhunk_home.join("data");
    fs::remove_file(data.join(".blindhunk-store")).unwrap();
    let report = report(&env, &repo);
    expect_store(&report, "untrusted", &data, &by_capture(&data));
    assert_eq!(run(&env, &repo, CAPTURE).status.code(), Some(0));
    let healed = self::report(&env, &repo);
    expect(&healed, "permissions", "store", "available", true, None);
}

#[test]
fn a_baseline_whose_file_git_cannot_read_is_unverified() {
    let env = Env::new();
    let repo = shallow_clone(&env);
    let mut wrong = Vec::new();
    let mut unread = |case: &str, id: &str, file: &Path| {
        let report = report(&env, &repo);
        let at = item(&report, "baselines", id);
        let remedy = format!(
            "make git read {}, then rerun blindhunk doctor",
            file.display()
        );
        let seen = (&at["status"], &at["determined"], &at["remedy"]);
        if seen != (&json!("unverified"), &json!(false), &json!(remedy)) {
            wrong.push(format!("{case}: {at}"));
        }
    };
    let shallow = repo.join(".git/shallow");
    if let Some(_mode) = locked(&shallow) {
        unread("closed shallow", "history", &shallow);
    }
    let main = repo.join(".git/refs/heads/main");
    let commit = fs::read(&main).unwrap();
    fs::write(&main, "junk\n").unwrap();
    unread("junk ref", "main", &main);
    fs::write(&main, commit).unwrap();
    if let Some(_mode) = locked(&repo.join(".git/refs/heads")) {
        unread("closed refs", "main", &main);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn gap_of(report: &Value, name: &str) -> String {
    let at = item(report, name, "/incomplete");
    assert_eq!(
        (&at["status"], &at["determined"]),
        (&json!("unverified"), &json!(false))
    );
    at["detail"].as_str().unwrap().to_owned()
}

fn not_seen(count: usize, first: &Path) -> String {
    format!(
        "paths not looked into: {count}, the first is {}",
        first.display()
    )
}

#[test]
fn only_names_that_are_there_make_members_manifests_and_languages() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    for name in ["gone/go.mod", "pipe/go.mod", "turned/go.mod"] {
        write(&repo.join(name), "", 0o644);
    }
    git(&env, &repo, &["add", "."]);
    git(&env, &repo, &["commit", "-q", "-m", "members"]);
    let head = git(&env, &repo, &["rev-parse", "HEAD"]);
    let entry = format!("160000,{},vendor/x.go", head.trim());
    git(
        &env,
        &repo,
        &["update-index", "--add", "--cacheinfo", &entry],
    );
    fs::create_dir_all(repo.join("vendor/x.go")).unwrap();
    for name in ["gone/go.mod", "pipe/go.mod", "turned/go.mod"] {
        fs::remove_file(repo.join(name)).unwrap();
    }
    mkfifo(&repo.join("pipe/go.mod"));
    fs::create_dir(repo.join("turned/go.mod")).unwrap();
    for (dir, target) in [
        ("linked", "../packages/a/package.json"),
        ("lost", "nowhere"),
    ] {
        fs::create_dir(repo.join(dir)).unwrap();
        symlink(target, repo.join(dir).join("package.json")).unwrap();
    }
    let report = finishes(&env, &repo);
    let members = ["linked", "packages/a", "packages/b"];
    assert_eq!(ids(&report, "packages"), members);
    assert_eq!(ids(&report, "languages"), ["javascript", "python", "rust"]);
}

/// The same in a directory: no pipe, no dangling link; an empty `.git` hides nothing.
#[test]
fn a_directory_counts_only_names_that_are_there() {
    let env = Env::new();
    let plain = base(&env).join("plain");
    mkfifo(&plain.join("pipe/go.mod"));
    fs::create_dir_all(plain.join("lost")).unwrap();
    symlink("nowhere", plain.join("lost/go.mod")).unwrap();
    write(&plain.join("real/Cargo.toml"), "", 0o644);
    fs::create_dir(plain.join("linked")).unwrap();
    symlink("../real/Cargo.toml", plain.join("linked/Cargo.toml")).unwrap();
    write(&plain.join("empty/package.json"), "{}", 0o644);
    fs::create_dir(plain.join("empty/.git")).unwrap();
    write(&plain.join("nested/go.mod"), "", 0o644);
    git(&env, &plain.join("nested"), &["init", "-q"]);
    symlink("real", plain.join("aside")).unwrap();
    let report = finishes(&env, &plain);
    assert_eq!(ids(&report, "packages"), ["empty", "linked", "real"]);
    assert_eq!(ids(&report, "languages"), ["javascript", "rust"]);
}

#[test]
fn a_name_or_entry_that_git_cannot_give_is_a_gap() {
    use std::os::unix::ffi::OsStrExt;
    let env = Env::new();
    let repo = doctor_mixed(&env);
    for name in [&b"p\xfe"[..], b"p\xff"] {
        let dir = repo.join(std::ffi::OsStr::from_bytes(name));
        write(&dir.join("package.json"), "{}", 0o644);
    }
    let report = report(&env, &repo);
    assert_eq!(counts(&report, "packages"), (2, 3, 1), "{report}");
    assert!(gap_of(&report, "packages").starts_with("paths not looked into: 2, "));
}

/// A `.git` that git does not take for a repository hides nothing.
#[test]
fn a_dot_git_that_is_no_repository_hides_nothing() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&repo.join("x/go.mod"), "", 0o644);
    fs::create_dir(repo.join("x/.git")).unwrap();
    write(&repo.join("x/locked/package.json"), "{}", 0o644);
    if let Some(_mode) = locked(&repo.join("x/locked")) {
        let report = self::report(&env, &repo);
        let detail = gap_of(&report, "packages");
        assert_eq!(detail, not_seen(1, &repo.join("x/locked")));
    }
}

#[test]
fn a_tracked_file_that_cannot_be_examined_is_a_gap() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let closed = chmod(&repo.join("packages/a"), 0o600);
    if fs::symlink_metadata(repo.join("packages/a/package.json")).is_err() {
        let report = self::report(&env, &repo);
        let first = repo.join("packages/a/index.js");
        assert_eq!(gap_of(&report, "packages"), not_seen(2, &first));
    }
    drop(closed);
}

#[test]
fn an_index_that_holds_a_path_twice_is_a_gap() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    for name in ["aa", "ab"] {
        write(&repo.join(name), "", 0o644);
    }
    git(&env, &repo, &["add", "aa", "ab"]);
    let index = repo.join(".git/index");
    let mut bytes = fs::read(&index).unwrap();
    let at = bytes.windows(3).position(|w| w == b"ab\0").unwrap();
    bytes[at + 1] = b'a';
    fs::write(&index, bytes).unwrap();
    let report = self::report(&env, &repo);
    let detail = gap_of(&report, "packages");
    assert!(detail.contains("twice"), "{detail}");
}

#[test]
fn tools_are_not_taken_from_a_repository_that_git_distrusts() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let script = "#!/bin/sh\n";
    write(&repo.join("bin/node"), script, 0o755);
    let tree = base(&env).join("tree");
    let at = tree.to_str().unwrap();
    git(&env, &repo, &["worktree", "add", "-q", "--detach", at]);
    let nested = repo.join("nested");
    fs::create_dir(&nested).unwrap();
    git(&env, &nested, &["init", "-q"]);
    let outside = base(&env).join("outside");
    write(&outside.join("node"), script, 0o755);
    symlink(&outside, repo.join("linked-bin")).unwrap();
    let with = |dir: &Path| format!("{}:{}", dir.display(), env.bin.display());
    let node = |cwd: &Path, path: &str| {
        let report = report_with_path(&env, cwd, path);
        let at = item(&report, "runners", "node");
        (at["status"].clone(), at["detail"].clone())
    };
    let skipped = (json!("missing"), json!(SKIPPED));
    let main_bin = with(&repo.join("bin"));
    let link = with(&repo.join("linked-bin"));
    let seen = [
        node(&tree, &main_bin),
        node(&nested, &main_bin),
        node(&repo, &link),
        // Found elsewhere, the skipped entry is not spoken of.
        node(&repo, &format!("{link}:{}", outside.display())),
    ];
    let found = (json!("available"), Value::Null);
    assert_eq!(seen, [skipped.clone(), skipped.clone(), skipped, found]);
}

#[test]
fn no_usable_git_and_a_bare_repository_name_no_git_init() {
    let env = Env::new();
    let empty = base(&env).join("nothing");
    fs::create_dir(&empty).unwrap();
    let report = report_with_path(&env, &empty, empty.to_str().unwrap());
    expect(&report, "vcs", "git", "missing", true, Some(INSTALL_GIT));
    let mut cmd = command(&env, &empty, &["doctor", "--json"]);
    let unset = parse(&cmd.env_remove("PATH").output().unwrap());
    for id in ["node", "python3"] {
        assert_eq!(item(&unset, "runners", id)["status"], "missing");
    }
    // Two of the three names of a bare repository make none.
    for (n, two) in [["objects", "refs"], ["HEAD", "refs"], ["HEAD", "objects"]]
        .iter()
        .enumerate()
    {
        let dir = base(&env).join(format!("two{n}"));
        for name in two {
            if *name == "HEAD" {
                write(&dir.join(name), "", 0o644);
            } else {
                fs::create_dir_all(dir.join(name)).unwrap();
            }
        }
        let report = self::report(&env, &dir);
        assert_eq!(item(&report, "vcs", "git")["status"], "missing", "{two:?}");
    }

    let bare = base(&env).join("b.git");
    let at = bare.to_str().unwrap();
    git(&env, &base(&env), &["init", "-q", "--bare", at]);
    for cwd in [bare.clone(), bare.join("refs")] {
        for path in [&env.bin, &empty] {
            let report = report_with_path(&env, &cwd, path.to_str().unwrap());
            expect(&report, "vcs", "git", "unverified", false, Some(BARE));
        }
    }
}

/// What `git.rs` distrusts is not known, so no tool is taken from anywhere.
#[test]
fn an_unusable_dot_git_leaves_every_tool_unverified() {
    let env = Env::new();
    let plain = base(&env).join("plain");
    write(&plain.join(".git"), &"x".repeat(5000), 0o644);
    write(&env.bin.join("node"), "#!/bin/sh\n", 0o755);
    let report = report(&env, &plain);
    for id in ["python3", "node", "docker"] {
        let at = item(&report, "runners", id);
        assert_eq!(
            (&at["status"], &at["determined"]),
            (&json!("unverified"), &json!(false)),
            "{at}"
        );
        assert!(field(&report, "runners", id, "detail").contains(".git"));
        assert_eq!(
            at["remedy"],
            "fix the git problem named in the detail, then rerun blindhunk doctor"
        );
    }
}

#[cfg(feature = "test-hooks")]
#[test]
fn after_a_run_past_its_limit_git_is_asked_nothing_more() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let exclude = repo.join(".git/info/exclude");
    let _ = fs::remove_file(&exclude);
    mkfifo(&exclude);
    let log = base(&env).join("spawned");
    let mut cmd = command(&env, &repo, &["doctor", "--json"]);
    let out = cmd
        .env("BLINDHUNK_TEST_GIT_TIMEOUT_MS", "3000")
        .env("BLINDHUNK_TEST_SPAWN_LOG", &log)
        .output()
        .unwrap();
    let report = parse(&out);
    assert!(gap_of(&report, "packages").contains("timed out"));
    let spawned = fs::read_to_string(&log).unwrap();
    let after = spawned.split("--others").nth(1).unwrap();
    assert_eq!(after.matches("tool:git").count(), 0, "{spawned}");
    for (id, status) in items(&report, "baselines") {
        assert_eq!(status, "unverified", "{id}");
        let detail = field(&report, "baselines", &id, "detail");
        assert_eq!(
            detail,
            "git is not asked again after a run hit its time limit"
        );
    }
}

#[test]
fn text_gives_the_reason_and_every_item_has_a_digest() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let data = env.blindhunk_home.join("data");
    write(&data.join("foreign"), "", 0o644);
    let report = report(&env, &repo);
    assert_eq!(
        store_item(&report).as_object().unwrap().get("digest"),
        Some(&Value::Null)
    );
    let text = run(&env, &repo, &["doctor"]);
    let text = String::from_utf8(text.stdout).unwrap();
    let line = format!(
        "store at {}: has no .blindhunk-store marker\n",
        data.display()
    );
    assert!(text.contains(&line), "{text}");
}

// What follows pins behaviour that had no test.

#[test]
fn no_found_tool_or_mapping_program_is_run() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let ran = base(&env).join("ran");
    let stub = format!("#!/bin/sh\necho ran >> '{}'\n", ran.display());
    for name in ["python3", "node", "tool"] {
        write(&env.bin.join(name), &stub, 0o755);
    }
    let tool = env.bin.join("tool");
    let toml = format!(
        "schema_version = 1\n[[runner]]\nid = \"m\"\nprogram = \"{}\"\nremedy = \"x\"\n",
        tool.display()
    );
    write(
        &env.blindhunk_home.join("config/runners.toml"),
        &toml,
        0o600,
    );
    let report = report(&env, &repo);
    for id in ["python3", "node", "mapping:m"] {
        expect(&report, "runners", id, "available", true, None);
    }
    assert_eq!(
        field(&report, "runners", "mapping:m", "path"),
        tool.to_str().unwrap()
    );
    assert!(!ran.exists(), "doctor ran a program");
}

#[test]
fn a_path_entry_inside_the_repository_is_skipped_whatever_it_links_to() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let outside = base(&env).join("outside");
    write(&outside.join("node"), "#!/bin/sh\n", 0o755);
    fs::create_dir(repo.join("tools")).unwrap();
    symlink(outside.join("node"), repo.join("tools/node")).unwrap();
    let link = base(&env).join("link");
    symlink(repo.join("tools"), &link).unwrap();
    // `../outside` leads to a `node` as well: no relative entry is looked into.
    for (entry, said) in [
        (repo.join("tools"), json!(SKIPPED)),
        (link, json!(SKIPPED)),
        (PathBuf::from("../outside"), Value::Null),
    ] {
        let path = format!("{}:{}", entry.display(), env.bin.display());
        let report = report_with_path(&env, &repo, &path);
        assert_eq!(item(&report, "runners", "node")["status"], "missing");
        assert_eq!(item(&report, "runners", "node")["detail"], said, "{path}");
    }
    // An entry outside whose `node` leads into the repository.
    let other = base(&env).join("other");
    fs::create_dir(&other).unwrap();
    write(&repo.join("real/node"), "#!/bin/sh\n", 0o755);
    symlink(repo.join("real/node"), other.join("node")).unwrap();
    let path = format!("{}:{}", other.display(), env.bin.display());
    let report = report_with_path(&env, &repo, &path);
    assert_eq!(field(&report, "runners", "node", "detail"), SKIPPED);

    // Git takes a dangling `.git` for none, and the lookup still keeps out of its holder.
    let loose = base(&env).join("loose");
    write(&loose.join("tools/node"), "#!/bin/sh\n", 0o755);
    fs::create_dir(loose.join("sub")).unwrap();
    symlink("nowhere", loose.join(".git")).unwrap();
    let report = report_with_path(
        &env,
        &loose.join("sub"),
        loose.join("tools").to_str().unwrap(),
    );
    assert_eq!(item(&report, "runners", "node")["status"], "missing");

    // Without git and below the root, the whole repository is still the repository.
    write(&repo.join("runners.toml"), "", 0o644);
    let empty = base(&env).join("nothing");
    fs::create_dir(&empty).unwrap();
    let path = format!("{}:{}", repo.join("tools").display(), empty.display());
    let report = report_with_path(&env, &repo.join("packages/a"), &path);
    assert_eq!(item(&report, "runners", "node")["status"], "missing");
    assert_eq!(
        item(&report, "runners", "runners.toml")["status"],
        "untrusted"
    );
}

#[test]
fn what_cannot_be_examined_is_unverified_not_absent() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let at = base(&env);
    let (first, second, good) = (at.join("first"), at.join("second"), at.join("good"));
    write(&good.join("node"), "#!/bin/sh\n", 0o755);
    let file = at.join("plain-file");
    write(&file, "", 0o644);
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    let toml = format!(
        "schema_version = 1\n\
         [[runner]]\nid = \"behind\"\nprogram = \"{}\"\nremedy = \"x\"\n\
         [[runner]]\nid = \"flat\"\nprogram = \"{}\"\nremedy = \"install flat\"\n\
         [[runner]]\nid = \"boxed\"\nprogram = \"/in\\u001Bimage\"\nimage = \"a@sha256:{}\"\nremedy = \"pull\"\n",
        first.join("tool").display(),
        file.display(),
        "0".repeat(64),
    );
    write(
        &env.blindhunk_home.join("config/runners.toml"),
        &toml,
        0o600,
    );
    let report = report_with_path(&env, &repo, env.bin.to_str().unwrap());
    expect(
        &report,
        "runners",
        "mapping:flat",
        "missing",
        true,
        Some("install flat"),
    );
    assert_eq!(
        field(&report, "runners", "mapping:flat", "detail"),
        "is not an executable file"
    );
    assert_eq!(
        field(&report, "runners", "mapping:boxed", "detail"),
        "the program is in the image, which is not looked at"
    );
    assert_eq!(
        field(&report, "runners", "mapping:boxed", "path"),
        "/in\\u{1b}image"
    );

    write(&repo.join(".git/shallow"), "garbage\n", 0o644);
    let report = self::report(&env, &repo);
    assert_eq!(item(&report, "baselines", "history")["determined"], false);
    assert!(!ids(&report, "baselines").contains(&"base".to_owned()));
    fs::remove_file(repo.join(".git/shallow")).unwrap();

    let (Some(_a), Some(_b)) = (locked(&first), locked(&second)) else {
        return;
    };
    let closed = format!(
        "{}:{}:{}:{}",
        file.display(),
        first.display(),
        second.display(),
        env.bin.display()
    );
    let report = report_with_path(&env, &repo, &closed);
    for id in ["node", "python3"] {
        assert_eq!(item(&report, "runners", id)["status"], "unverified");
        assert_eq!(item(&report, "runners", id)["determined"], false);
        let said = format!("the PATH entry {} cannot be examined", first.display());
        assert_eq!(field(&report, "runners", id, "detail"), said);
    }
    expect(
        &report,
        "runners",
        "mapping:behind",
        "unverified",
        false,
        Some("x"),
    );
    let good_after = format!("{closed}:{}", good.display());
    let report = report_with_path(&env, &repo, &good_after);
    expect(&report, "runners", "node", "available", true, None);
}

#[test]
fn members_are_the_directories_with_a_manifest_tracked_or_not() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&repo.join("docs/x.md"), "", 0o644);
    write(&repo.join("new/package.json"), "{}", 0o644);
    write(&repo.join("my_node_modules/package.json"), "{}", 0o644);
    write(
        &repo.join("packages/a/node_modules/dep/package.json"),
        "{}",
        0o644,
    );
    // Git is told the truth about the case of names, so this pattern matches nothing.
    git(&env, &repo, &["config", "core.ignoreCase", "true"]);
    write(&repo.join(".git/info/exclude"), "NEW/\n", 0o644);
    let report = report(&env, &repo);
    assert_eq!(
        ids(&report, "packages"),
        ["my_node_modules", "new", "packages/a", "packages/b"]
    );
}

#[test]
fn a_directory_says_what_it_could_not_list_and_nothing_else() {
    let env = Env::new();
    let plain = base(&env).join("plain");
    copy_fixture("repos/doctor-mixed", &plain);
    // None of these is looked into, so none is a gap.
    write(&plain.join(".git/in/go.mod"), "", 0o644);
    write(&plain.join("node_modules/in/go.mod"), "", 0o644);
    write(&plain.join("cloned/in/go.mod"), "", 0o644);
    git(&env, &plain.join("cloned"), &["init", "-q"]);
    write(&plain.join("pointed/in/go.mod"), "", 0o644);
    write(&plain.join("pointed/.git"), "gitdir: nowhere\n", 0o644);
    write(&plain.join(".blindhunk"), "", 0o644);
    let skipped = [".git/in", "node_modules/in", "cloned/in", "pointed/in"];
    let skipped: Vec<_> = skipped
        .iter()
        .filter_map(|d| locked(&plain.join(d)))
        .collect();
    let file = plain.join("Cargo.toml");
    let path = format!("{}:{}", file.display(), env.bin.display());
    let report = report_with_path(&env, &plain, &path);
    assert_eq!(counts(&report, "packages"), (2, 2, 0), "{report}");
    assert_eq!(counts(&report, "runners"), (0, 3, 0), "{report}");
    drop(skipped);

    let shut: Vec<PathBuf> = (0..8).map(|i| plain.join(format!("shut{i}"))).collect();
    for dir in &shut {
        write(&dir.join("go.mod"), "", 0o644);
    }
    let guards: Vec<_> = shut.iter().rev().filter_map(|d| locked(d)).collect();
    if guards.len() == shut.len() {
        let report = self::report(&env, &plain);
        assert_eq!(gap_of(&report, "packages"), not_seen(8, &shut[0]));
        assert_eq!(
            field(&report, "packages", "/incomplete", "remedy"),
            format!(
                "make {} a readable path with a UTF-8 name, then rerun blindhunk doctor",
                shut[0].display()
            )
        );
    }
    drop(guards);

    // A directory below the root, which the walk finds only when it goes into it.
    let below = base(&env).join("below");
    write(&below.join("x/package.json"), "", 0o644);
    fs::create_dir(below.join("x/.git")).unwrap();
    let listed = chmod(&below.join("x"), 0o111);
    if fs::read_dir(below.join("x")).is_err() {
        let report = self::report(&env, &below);
        assert_eq!(gap_of(&report, "manifests"), not_seen(1, &below.join("x/")));
    }
    drop(listed);

    let _mode = chmod(&plain, 0o111);
    if fs::read_dir(&plain).is_err() {
        let report = self::report(&env, &plain);
        assert!(gap_of(&report, "manifests").starts_with("cannot be listed: "));
        assert_eq!(
            field(&report, "manifests", "/incomplete", "remedy"),
            readable(&plain)
        );
        assert_eq!(counts(&report, "manifests"), (0, 1, 1));
    }
}

/// The walk for closed directories of a work tree looks into none of these.
#[test]
fn what_a_work_tree_does_not_list_is_no_gap() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&repo.join("cloned/x"), "", 0o644);
    git(&env, &repo.join("cloned"), &["init", "-q"]);
    let head = git(&env, &repo, &["rev-parse", "HEAD"]);
    let entry = format!("160000,{},vendor/sub", head.trim());
    git(
        &env,
        &repo,
        &["update-index", "--add", "--cacheinfo", &entry],
    );
    let closed = [
        ".git/in",
        "node_modules/in",
        ".venv/in",
        "cloned/in",
        "vendor/sub/in",
    ];
    for dir in closed {
        write(&repo.join(dir).join("go.mod"), "", 0o644);
    }
    let _guards: Vec<_> = closed
        .iter()
        .filter_map(|d| locked(&repo.join(d)))
        .collect();
    let report = report(&env, &repo);
    assert_eq!(counts(&report, "packages"), (2, 2, 0), "{report}");
}

#[test]
fn a_long_list_is_cut_after_the_first_200() {
    let env = Env::new();
    let many = base(&env).join("many");
    for i in 0..205 {
        write(&many.join(format!("p{i:03}/package.json")), "{}", 0o644);
    }
    let report = report(&env, &many);
    let all = ids(&report, "packages");
    assert_eq!((all[0].as_str(), all[199].as_str()), ("p000", "p199"));
    assert_eq!(field(&report, "packages", "p000", "path"), "p000");
    let cut = |key| field(&report, "packages", "/truncated", key).to_owned();
    assert_eq!(cut("detail"), "5 more are not listed: the report holds 200");
    assert_eq!(
        cut("remedy"),
        format!("list the files below {} to see the rest", many.display())
    );
}

#[test]
fn every_manifest_and_extension_names_its_language() {
    let env = Env::new();
    let table = [
        ("Cargo.toml", "rust"),
        ("package.json", "javascript"),
        ("pyproject.toml", "python"),
        ("go.mod", "go"),
        ("a.min.c", "c"),
        ("a.min.h", "c"),
        ("a.min.cc", "cpp"),
        ("a.min.cpp", "cpp"),
        ("a.min.hpp", "cpp"),
        ("a.min.cs", "csharp"),
        ("a.min.go", "go"),
        ("a.min.java", "java"),
        ("a.min.js", "javascript"),
        ("a.min.jsx", "javascript"),
        ("a.min.mjs", "javascript"),
        ("a.min.cjs", "javascript"),
        ("a.min.kt", "kotlin"),
        ("a.min.php", "php"),
        ("a.min.py", "python"),
        ("a.min.pyi", "python"),
        ("a.min.rb", "ruby"),
        ("a.min.rs", "rust"),
        ("a.min.sh", "shell"),
        ("a.min.swift", "swift"),
        ("a.min.ts", "typescript"),
        ("a.min.tsx", "typescript"),
        ("a.min.mts", "typescript"),
        ("a.min.cts", "typescript"),
        ("a.min.svelte", "svelte"),
    ];
    for (n, (name, language)) in table.into_iter().enumerate() {
        let dir = base(&env).join(n.to_string());
        write(&dir.join("x").join(name), "", 0o644);
        let report = report(&env, &dir);
        assert_eq!(ids(&report, "languages"), [language], "{name}");
        let manifest = !name.starts_with("a.");
        let member = if manifest { &["x"][..] } else { &[] };
        assert_eq!(ids(&report, "packages"), member, "{name}");
    }
}

#[test]
fn a_tag_of_a_base_name_decides_nothing() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    for name in ["main", "origin/main"] {
        let gone = "1111111111111111111111111111111111111111\n";
        write(&repo.join(".git/refs/tags").join(name), gone, 0o644);
    }
    let report = report(&env, &repo);
    for name in ["main", "origin/main"] {
        expect(&report, "baselines", name, "available", true, None);
    }
}

/// For a ref that is not there `rev-parse` takes a branch or tag that spells its full name.
#[test]
fn a_ref_that_spells_a_base_name_is_no_base() {
    for kind in ["branch", "tag"] {
        let env = Env::new();
        let repo = base(&env).join("plain");
        fs::create_dir(&repo).unwrap();
        git(&env, &repo, &["init", "-q", "-b", "work"]);
        git(&env, &repo, &["commit", "-q", "--allow-empty", "-m", "i"]);
        git(&env, &repo, &[kind, "refs/heads/main"]);
        let report = report(&env, &repo);
        expect(&report, "baselines", "base", "missing", true, Some(NO_BASE));
        assert_eq!(ids(&report, "baselines"), ["history", "base"], "{kind}");
    }
}

/// A reftable holds a symbolic ref as no file, so the remedy cannot be to make one readable.
#[test]
fn a_dangling_alias_branch_in_a_reftable_is_removed_by_its_name() {
    let env = Env::new();
    let repo = base(&env).join("tables");
    fs::create_dir(&repo).unwrap();
    let init = ["init", "-q", "--ref-format=reftable", "-b", "main"];
    if !try_git(&env, &repo, &init) {
        return not_run("this git has no reftable");
    }
    git(&env, &repo, &["commit", "-q", "--allow-empty", "-m", "i"]);
    let master = "refs/heads/master";
    git(&env, &repo, &["symbolic-ref", master, "refs/heads/main"]);
    git(&env, &repo, &["branch", "-q", "-m", "main", "trunk"]);
    let report = report(&env, &repo);
    let remedy = format!("run `git symbolic-ref -d {master}`, then rerun blindhunk doctor");
    let at = "master";
    expect(&report, "baselines", at, "unverified", false, Some(&remedy));
    git(&env, &repo, &["symbolic-ref", "-d", master]);
    let healed = self::report(&env, &repo);
    assert_eq!(ids(&healed, "baselines"), ["history", "base"]);
}

#[test]
fn every_base_ref_that_resolves_is_listed() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    git(
        &env,
        &repo,
        &["update-ref", "-d", "refs/remotes/origin/main"],
    );
    let report = report(&env, &repo);
    assert_eq!(ids(&report, "baselines"), ["history", "main"]);
    for name in [
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
        "refs/heads/master",
    ] {
        git(&env, &repo, &["update-ref", name, "HEAD"]);
    }
    let report = self::report(&env, &repo);
    assert_eq!(
        ids(&report, "baselines"),
        [
            "history",
            "origin/HEAD",
            "origin/main",
            "origin/master",
            "main",
            "master"
        ]
    );
}

#[test]
fn the_text_shows_each_status() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&env.bin.join("python3"), "#!/bin/sh\n", 0o755);
    write(&env.bin.join("docker"), "#!/bin/sh\n", 0o755);
    write(&repo.join("runners.toml"), "", 0o644);
    let config = env.blindhunk_home.join("config/runners.toml");
    write(&config, "schema_version = 1\nextra = 1\n", 0o600);
    let report = report(&env, &repo);
    let message = field(&report, "runners", "user-runners.toml", "detail");
    let out = run(&env, &repo, &["doctor"]);
    let (root, bin) = (repo.display(), env.bin.display());
    let id = report["root"]["root_id"].as_str().unwrap();
    let config = config.display();
    let expected = format!(
        "doctor.v1 (tier inspect)
root: {root} (git, {id})

vcs: 1 of 1 available, 0 unknown
  available    git at {root}

packages: 2 of 2 available, 0 unknown
  available    packages/a
  available    packages/b

languages: 3 of 3 available, 0 unknown
  available    javascript
  available    python
  available    rust

manifests: 3 of 3 available, 0 unknown
  available    Cargo.toml
  available    packages/a/package.json
  available    packages/b/pyproject.toml

runners: 1 of 5 available, 1 unknown
  available    python3 (version unknown) at {bin}/python3
  missing      node (version unknown)
    remedy: install Node.js so that `node --version` succeeds
  unverified   docker (version unknown) at {bin}/docker: the daemon is not asked
    remedy: {DOCKER_REMEDY}
  incompatible user-runners.toml at {config}: {message}
    remedy: fix extra in {config}
  untrusted    runners.toml at {root}/runners.toml: a repository never sets runners; it is not read
    remedy: move it to {config}

baselines: 3 of 3 available, 0 unknown
  available    history
  available    origin/main
  available    main

permissions: 0 of 1 available, 0 unknown
  missing      store
    remedy: {FIX_STORE}
"
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.split_once("\npolicy: ").unwrap().0, expected);
    assert!(text.ends_with('\n') && !text.ends_with("\n\n"), "{text}");
}

#[test]
fn the_gravest_of_two_faults_decides_the_store_item() {
    let newer = |path: &Path| {
        rusqlite::Connection::open(path)
            .unwrap()
            .pragma_update(None, "user_version", 99)
            .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    let broken = |path: &Path| write(path, "not a database at all, and long", 0o600);
    let setup = |env: &Env| {
        let store = Store::open(&location(env)).unwrap();
        drop(store.setup(SetupScope::User).unwrap());
        env.blindhunk_home.join("data/user/setup.sqlite")
    };

    // A good history before a newer setup database.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    history(&env, &repo);
    newer(&setup(&env));
    let item = report(&env, &repo);
    assert_eq!(store_item(&item)["reason"], "newer_schema");
    assert_eq!(
        store_item(&item)["detail"],
        "has schema v99, this build knows v1"
    );

    // An unreadable setup database and a newer cache.
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let db = history(&env, &repo);
    let user = setup(&env);
    broken(&user);
    let dir = env
        .blindhunk_home
        .join("cache/roots")
        .join(db.parent().unwrap().file_name().unwrap());
    write(&dir.join("cache.sqlite"), "", 0o600);
    let _mode = chmod(&dir, 0o700);
    newer(&dir.join("cache.sqlite"));
    assert_eq!(store_item(&report(&env, &repo))["reason"], "newer_schema");

    // Two unreadable ones: the first is named.
    broken(&dir.join("cache.sqlite"));
    let report = report(&env, &repo);
    assert_eq!(store_item(&report)["path"], user.to_str().unwrap());

    // An unreadable one and a key of a wrong mode.
    let key = env.blindhunk_home.join("data/key");
    let _key = chmod(&key, 0o400);
    expect_store(&self::report(&env, &repo), "untrusted", &key, FIX_STORE);

    // An unmarked data directory and a cache marker of a wrong mode.
    let Location { data, cache } = location(&env);
    fs::remove_file(data.join(".blindhunk-store")).unwrap();
    let _marker = chmod(&cache.join(".blindhunk-store"), 0o644);
    let report = self::report(&env, &repo);
    assert_eq!(store_item(&report)["path"], data.to_str().unwrap());
    assert_eq!(
        store_item(&report)["reason"],
        "has no .blindhunk-store marker"
    );
}

#[test]
fn a_planted_file_is_reported_however_little_can_be_said_of_it() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    symlink("nowhere", repo.join("runners.toml")).unwrap();
    write(&repo.join(".blindhunk/x"), "", 0o644);
    let _mode = locked(&repo.join(".blindhunk"));
    let report = report(&env, &repo);
    let at = |id| field(&report, "runners", id, "path").to_owned();
    assert_eq!(
        at("runners.toml"),
        repo.join("runners.toml").to_str().unwrap()
    );
    assert_eq!(
        item(&report, "runners", "runners.toml")["status"],
        "untrusted"
    );
    if _mode.is_some() {
        let hidden = item(&report, "runners", ".blindhunk/runners.toml");
        assert_eq!(
            (&hidden["status"], &hidden["determined"]),
            (&json!("unverified"), &json!(false))
        );
    }

    // The user's own file, also through a link to the configuration.
    let toml = "schema_version = 1\n";
    write(&env.blindhunk_home.join("config/runners.toml"), toml, 0o600);
    let link = base(&env).join("home-link");
    symlink(&env.blindhunk_home, &link).unwrap();
    let mut cmd = command(&env, &link.join("config"), &["doctor", "--json"]);
    let own = parse(&cmd.env("BLINDHUNK_HOME", &link).output().unwrap());
    assert!(!ids(&own, "runners").contains(&"runners.toml".to_owned()));
}

#[test]
fn text_from_outside_is_cut_and_escaped() {
    let env = Env::new();
    let repo = base(&env).join("new\nline");
    copy_fixture("repos/doctor-mixed", &repo);
    write(&repo.join("runners.toml"), "", 0o644);
    let long = |n: usize| "r".repeat(n);
    let toml: String = [512, 513]
        .iter()
        .map(|n| {
            format!(
                "[[runner]]\nid = \"m{n}\"\nprogram = \"/gone\"\nremedy = \"{}\"\n",
                long(*n)
            )
        })
        .collect();
    let cut = format!(
        "[[runner]]\nid = \"mc\"\nprogram = \"/gone\"\nremedy = \"{}{}\"\n",
        "\\u001B".repeat(100),
        long(500)
    );
    let toml = format!("schema_version = 1\n{toml}{cut}");
    write(
        &env.blindhunk_home.join("config/runners.toml"),
        &toml,
        0o600,
    );
    let shown = repo.to_str().unwrap().replace('\n', "\\u{a}");
    let report = report(&env, &repo);
    assert_eq!(report["root"]["path"], shown.as_str());
    assert_eq!(
        field(&report, "runners", "runners.toml", "path"),
        format!("{shown}/runners.toml")
    );
    assert_eq!(
        field(&report, "runners", "mapping:m512", "remedy"),
        long(512)
    );
    assert_eq!(
        field(&report, "runners", "mapping:m513", "remedy"),
        format!("{}...", long(512))
    );
    // Cut first, then escaped.
    assert_eq!(
        field(&report, "runners", "mapping:mc", "remedy"),
        format!("{}{}...", "\\u{1b}".repeat(100), long(412))
    );

    // What git quotes of the repository's config stays on one line.
    git(&env, &repo, &["init", "-q"]);
    git(&env, &repo, &["config", "core.bare", "a\nb"]);
    let report = self::report(&env, &repo);
    let detail = field(&report, "vcs", "git", "detail");
    assert!(
        detail.contains("\\u{a}") && !detail.contains('\n'),
        "{detail}"
    );

    fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&env, &repo, &["init", "-q"]);
    git(&env, &repo, &["config", "core.worktree", "/a\nb"]);
    let out = run(&env, &repo, &["doctor", "--json"]);
    let body: Value = serde_json::from_slice(&out.stderr).unwrap();
    let said = body["error"]["message"].as_str().unwrap();
    assert!(said.contains("\\u{a}") && !said.contains('\n'), "{said}");
}

#[test]
fn a_pipe_named_like_a_manifest_is_not_read() {
    let env = Env::new();
    let plain = base(&env).join("plain");
    for name in ["Cargo.toml", "package.json", "pyproject.toml", "go.mod"] {
        mkfifo(&plain.join(name));
    }
    let report = finishes(&env, &plain);
    assert_eq!(ids(&report, "manifests"), Vec::<String>::new());
}

#[test]
fn the_steps_keep_the_policy_of_the_run() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    write(&repo.join("p.toml"), "schema_version = 1\n", 0o644);
    let said = || {
        let out = run(&env, &repo, &["doctor", "--policy", "p.toml"]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let now = said();
    assert!(
        now.contains("next step: blindhunk init --policy=p.toml\n"),
        "{now}"
    );
    assert_eq!(run(&env, &repo, &["init", "--yes"]).status.code(), Some(0));
    let now = said();
    assert!(
        now.contains("next step: blindhunk install --policy=p.toml\n"),
        "{now}"
    );
}

#[test]
fn a_doctor_that_cannot_write_its_report_repeats_the_policy() {
    let env = Env::new();
    let repo = doctor_mixed(&env);
    let policy = env.root.path().join("p.toml");
    fs::write(&policy, "schema_version = 1\n").unwrap();
    let flag = format!("--policy={}", policy.display());
    let mut cmd = command(&env, &repo, &["doctor", &flag, "--json"]);
    cmd.stdout(fs::File::create("/dev/full").unwrap());
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains(&format!("blindhunk doctor {flag}")), "{said}");

    let out = run(&env, &repo, &["doctor", "--fix", &flag]);
    let said = String::from_utf8_lossy(&out.stdout);
    let header = format!("fixes (`blindhunk doctor {flag}` reports what else is open):");
    assert!(said.starts_with(&header), "{said}");
}
