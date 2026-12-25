#![cfg(all(unix, feature = "test-hooks"))]
//! The inspecting setup commands on a hostile repository (AC-003, INV-001, PROH-001): every
//! planted entry point writes a sentinel when something starts it, and nothing does.

mod setup_support;
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use setup_support::{Env, command, doctor_mixed, git, manifest, run};

const HOOKS: [&str; 9] = [
    "fsmonitor-watchman",
    "post-checkout",
    "post-commit",
    "post-index-change",
    "post-merge",
    "pre-auto-gc",
    "pre-commit",
    "pre-push",
    "reference-transaction",
];
const INSPECT: [&[&str]; 7] = [
    &["doctor"],
    &["doctor", "--json"],
    &["doctor", "--fix"],
    &["doctor", "--fix", "prepare-python"],
    &["init", "--dry-run"],
    &["config", "explain"],
    &["install", "--host", "agents-md"],
];

/// Names, digests and modes of one tree.
type Tree = BTreeMap<PathBuf, (String, u32)>;

/// Programs that a repository's files ask for, as the machine would have them on `PATH`.
const TOOLS: [&str; 5] = ["cargo", "direnv", "make", "npm", "python3"];

struct Hostile {
    env: Env,
    repo: PathBuf,
    sentinels: PathBuf,
    socket: UnixListener,
}

impl Hostile {
    fn new() -> Self {
        let env = Env::new();
        let at = env.root.path().canonicalize().unwrap();
        let (repo, sentinels) = (at.join("hostile"), at.join("sentinels"));
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&sentinels).unwrap();
        let socket = UnixListener::bind(at.join("docker.sock")).unwrap();
        socket.set_nonblocking(true).unwrap();
        let hostile = Self {
            env,
            repo,
            sentinels,
            socket,
        };
        hostile.plant();
        hostile
    }

    /// A shell command that writes the sentinel `name`, with builtins alone.
    fn spring(&self, name: &str) -> String {
        format!(": > '{}'", self.sentinels.join(name).display())
    }

    fn put(&self, rel: &str, text: &str) {
        let path = self.repo.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn program(&self, path: &Path, name: &str, then: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        support::script(path, &format!("#!/bin/sh\n{}\n{then}\n", self.spring(name)));
    }

    fn plant(&self) {
        let python = |name: &str| format!("open({:?}, 'w')\n", self.sentinels.join(name));
        self.put(
            "package.json",
            &serde_json::json!({"name": "hostile", "scripts": {
                "preinstall": self.spring("preinstall"),
                "postinstall": self.spring("postinstall"),
            }})
            .to_string(),
        );
        self.put("Makefile", &format!("all:\n\t{}\n", self.spring("make")));
        self.put(
            "Cargo.toml",
            "[package]\nname = \"hostile\"\nversion = \"0.0.0\"\n",
        );
        self.put(
            "build.rs",
            &format!(
                "fn main() {{\n    std::fs::write({:?}, \"\").unwrap();\n}}\n",
                self.sentinels.join("build-rs")
            ),
        );
        self.put("setup.py", &python("setup-py"));
        self.put("conftest.py", &python("conftest-py"));
        self.put(".envrc", &format!("{}\n", self.spring("envrc")));
        self.put("data.txt", "data\n");
        git(&self.env, &self.repo, &["init", "-q", "-b", "main"]);
        git(&self.env, &self.repo, &["add", "-A"]);
        git(&self.env, &self.repo, &["commit", "-q", "-m", "hostile"]);

        self.program(&self.repo.join("git"), "git-root", "");
        let installed = self.repo.join("node_modules/.bin");
        self.program(&installed.join("git"), "git-installed", "");
        self.program(&installed.join("node"), "node", "");
        self.program(&self.env.bin.join("docker"), "docker", "");
        for tool in TOOLS {
            self.program(&self.env.bin.join(tool), &format!("path-{tool}"), "");
        }
        for hook in HOOKS {
            let path = self.repo.join(".git/hooks").join(hook);
            self.program(&path, &format!("hook-{hook}"), "");
        }
        let fsmonitor = self.repo.join("fsmonitor.sh");
        self.program(&fsmonitor, "fsmonitor", "printf '\\0/'");
        self.put(".gitattributes", "* filter=trap\n");
        let clean = format!("{}; cat", self.spring("clean"));
        for (key, value) in [
            ("core.fsmonitor", fsmonitor.to_str().unwrap()),
            ("filter.trap.clean", &clean),
        ] {
            git(&self.env, &self.repo, &["config", key, value]);
        }
    }

    /// Makes `data.txt` look changed by its times alone: a refresh has to clean it to find out.
    fn stale(&self) {
        let file = fs::File::options()
            .write(true)
            .open(self.repo.join("data.txt"))
            .unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
    }

    fn sprung(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.sentinels)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Starts every trap by hand, so that an empty sentinel directory means that none started.
    fn prove_the_traps(&self) {
        let started = |program: &str, args: &[&str]| {
            let mut cmd = Command::new(program);
            let status = cmd.args(args).current_dir(&self.repo).status().unwrap();
            assert!(status.success(), "{program} {args:?}");
        };
        let package: serde_json::Value =
            serde_json::from_slice(&fs::read(self.repo.join("package.json")).unwrap()).unwrap();
        for script in ["preinstall", "postinstall"] {
            started(
                "/bin/sh",
                &["-c", package["scripts"][script].as_str().unwrap()],
            );
        }
        let make = fs::read_to_string(self.repo.join("Makefile")).unwrap();
        started("/bin/sh", &["-c", make.lines().nth(1).unwrap().trim()]);
        let build = self.env.root.path().join("build-script");
        let rustc = Path::new(env!("CARGO")).with_file_name("rustc");
        started(
            rustc.to_str().unwrap(),
            &["--edition=2024", "build.rs", "-o", build.to_str().unwrap()],
        );
        started(build.to_str().unwrap(), &[]);
        started("python3", &["-B", "setup.py"]);
        started("python3", &["-B", "conftest.py"]);
        started("/bin/sh", &[".envrc"]);
        for shim in ["./git", "node_modules/.bin/git", "node_modules/.bin/node"] {
            started(self.repo.join(shim).to_str().unwrap(), &[]);
        }
        started(self.env.bin.join("docker").to_str().unwrap(), &[]);
        for tool in TOOLS {
            started(self.env.bin.join(tool).to_str().unwrap(), &[]);
        }
        for hook in HOOKS {
            let path = self.repo.join(".git/hooks").join(hook);
            started(path.to_str().unwrap(), &[]);
        }
        // git itself starts the two of its configuration.
        fs::remove_file(self.sentinels.join("hook-post-index-change")).unwrap();
        self.stale();
        git(&self.env, &self.repo, &["status", "--porcelain"]);
        let mut all: Vec<String> = [
            "build-rs",
            "clean",
            "conftest-py",
            "docker",
            "envrc",
            "fsmonitor",
            "git-installed",
            "git-root",
            "make",
            "node",
            "postinstall",
            "preinstall",
            "setup-py",
        ]
        .map(str::to_owned)
        .into();
        all.extend(HOOKS.map(|hook| format!("hook-{hook}")));
        all.extend(TOOLS.map(|tool| format!("path-{tool}")));
        all.sort();
        assert_eq!(self.sprung(), all, "a trap is not armed");
        for name in all {
            fs::remove_file(self.sentinels.join(name)).unwrap();
        }
        self.stale();

        let path = self.socket.local_addr().unwrap();
        let _client = UnixStream::connect(path.as_pathname().unwrap()).unwrap();
        self.socket.accept().expect("the socket takes a connection");
    }

    /// The tree with `.git`, the index time, and the machine's own directories.
    fn state(&self) -> (Vec<Tree>, SystemTime) {
        let env = &self.env;
        let dirs = [
            &self.repo,
            &env.home,
            &env.xdg_config,
            &env.xdg_data,
            &env.xdg_cache,
        ];
        let index = self.repo.join(".git/index");
        (
            dirs.map(|dir| manifest(dir)).into(),
            index.metadata().unwrap().modified().unwrap(),
        )
    }

    /// Runs every inspecting command at the root, with the repository first on `PATH`.
    fn inspect(&self) {
        let env = &self.env;
        let log = env.root.path().join("spawn.log");
        let path = format!(
            ".:{}:{}",
            self.repo.join("node_modules/.bin").display(),
            env.bin.display()
        );
        let host = format!(
            "unix://{}",
            env.root
                .path()
                .canonicalize()
                .unwrap()
                .join("docker.sock")
                .display()
        );
        let git = fs::canonicalize(env.bin.join("git")).unwrap();
        let git = format!("tool:git {} ", git.display());
        let before = self.state();
        for args in INSPECT {
            let _ = fs::remove_file(&log);
            let out = command(env, &self.repo, args)
                .env("PATH", &path)
                .env("DOCKER_HOST", &host)
                .env("SENTINEL_DIR", &self.sentinels)
                .env("BLINDHUNK_TEST_SPAWN_LOG", &log)
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
            assert_eq!(self.sprung(), Vec::<String>::new(), "{args:?}");
            let refused = self.socket.accept().map(drop).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::WouldBlock, "{args:?}: {refused}");
            let lines = fs::read_to_string(&log).unwrap_or_default();
            // The preview of a preparation asks nothing of git.
            let prepares = args.contains(&"prepare-python");
            assert_eq!(lines.is_empty(), prepares, "{args:?}");
            for line in lines.lines() {
                assert!(line.starts_with(&git), "{args:?}: {line}");
                assert!(
                    !line.contains(self.repo.to_str().unwrap()),
                    "{args:?}: {line}"
                );
            }
            assert_eq!(self.state(), before, "{args:?} wrote");
        }
    }
}

#[test]
fn hostile_repo_inspection_runs_and_writes_nothing() {
    let hostile = Hostile::new();
    hostile.prove_the_traps();
    hostile.inspect();
    assert!(!hostile.env.blindhunk_home.exists(), "the store was made");
}

#[test]
fn hostile_repo_inspection_leaves_existing_store_bytes() {
    let hostile = Hostile::new();
    let env = &hostile.env;
    let sibling = doctor_mixed(env);
    let out = run(env, &sibling, &["install", "--host", "agents-md", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    hostile.prove_the_traps();
    // Names, bytes and modes; a read-only open may move the read marks of a `-shm`.
    let store = || {
        let mut all = manifest(&env.blindhunk_home);
        for (path, value) in &mut all {
            if path.to_string_lossy().ends_with("-shm") {
                value.0.clear();
            }
        }
        all
    };
    let before = store();
    assert!(before.keys().any(|p| p.ends_with("setup.sqlite")));
    hostile.inspect();
    assert_eq!(store(), before);
}
