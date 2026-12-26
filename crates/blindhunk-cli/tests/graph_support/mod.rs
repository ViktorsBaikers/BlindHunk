#![allow(
    dead_code,
    reason = "each impact test binary uses only some of these helpers"
)]
//! Shared support of the `impact` tests (INV-008) over `setup_support::Env`: fixture repositories
//! with fixed history, the hostile and shallow variants and the `impact` runner. A test binary
//! declares `mod support; mod setup_support; mod graph_support;`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::setup_support::{self, Env};
use crate::support;

/// Later than every commit of a fixture history.
const LATER: &str = "2026-04-01 12:00:00 +0000";

/// A fixture repository in its private machine.
pub struct TempRepo {
    pub env: Env,
    pub dir: PathBuf,
}

impl TempRepo {
    pub fn write(&self, rel: &str, bytes: impl AsRef<[u8]>) {
        let path = self.dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    pub fn git(&self, args: &[&str]) -> String {
        setup_support::git(&self.env, &self.dir, args)
    }

    pub fn commit_all(&self, message: &str) {
        self.git(&["add", "-A"]);
        commit(&self.env, &self.dir, message, LATER);
    }

    pub fn impact(&self, args: &[&str]) -> Output {
        impact(&self.env, &self.dir, args)
    }
}

/// `fixtures/graph/<name>` as a repository with the history of its `history.toml`; `expected.json`
/// and `history.toml` are not part of it.
pub fn fixture(name: &str) -> TempRepo {
    let env = Env::new();
    let dir = setup_support::base(&env).join(name);
    setup_support::copy_fixture(&format!("graph/{name}"), &dir);
    let history = fs::read_to_string(dir.join("history.toml")).unwrap();
    fs::remove_file(dir.join("history.toml")).unwrap();
    fs::remove_file(dir.join("expected.json")).unwrap();
    build_history(&env, &dir, &history);
    TempRepo { env, dir }
}

/// The committed `expected.json` of a fixture.
pub fn expected(name: &str) -> Value {
    let path = setup_support::repo_root().join(format!("fixtures/graph/{name}/expected.json"));
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[derive(Deserialize)]
struct History {
    commit: Vec<Commit>,
}

/// Applied in field order.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Commit {
    date: String,
    message: String,
    /// Directories or files to move.
    #[serde(default)]
    rename: Vec<Rename>,
    /// Filler files; `{i}` in the name and the text counts from 1.
    #[serde(default)]
    generate: Vec<Generate>,
    /// Earlier versions of fixture files.
    #[serde(default)]
    write: BTreeMap<String, String>,
    /// Fixture files that get their committed bytes.
    #[serde(default)]
    add: Vec<String>,
    /// Every fixture file that no commit writes or adds.
    #[serde(default)]
    rest: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    from: String,
    to: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Generate {
    dir: String,
    name: String,
    count: u32,
    text: String,
}

fn read_tree(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            read_tree(root, &path, out);
        } else {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            out.insert(rel, fs::read(&path).unwrap());
        }
    }
}

/// Turns the files of `dir` into the commits of `history`, with fixed author, committer and dates;
/// the work tree ends clean, with every file of `dir` as it was.
pub fn build_history(env: &Env, dir: &Path, history: &str) {
    let history: History = toml::from_str(history).unwrap();
    let mut files = BTreeMap::new();
    read_tree(dir, dir, &mut files);
    fs::remove_dir_all(dir).unwrap();
    fs::create_dir(dir).unwrap();
    setup_support::git(env, dir, &["init", "-q", "-b", "main", "--template="]);
    let write = |rel: &str, bytes: &[u8]| {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    };
    let named: BTreeSet<&String> = history
        .commit
        .iter()
        .flat_map(|c| c.add.iter().chain(c.write.keys()))
        .collect();
    for commit in &history.commit {
        for Rename { from, to } in &commit.rename {
            fs::create_dir_all(dir.join(to).parent().unwrap()).unwrap();
            fs::rename(dir.join(from), dir.join(to)).unwrap();
        }
        for made in &commit.generate {
            for i in 1..=made.count {
                let fill = |text: &str| text.replace("{i}", &i.to_string());
                let rel = format!("{}/{}", made.dir, fill(&made.name));
                write(&rel, fill(&made.text).as_bytes());
            }
        }
        for (rel, text) in &commit.write {
            write(rel, text.as_bytes());
        }
        for rel in &commit.add {
            write(rel, &files[rel]);
        }
        if commit.rest {
            for (rel, bytes) in files.iter().filter(|(rel, _)| !named.contains(rel)) {
                write(rel, bytes);
            }
        }
        setup_support::git(env, dir, &["add", "-A"]);
        self::commit(env, dir, &commit.message, &commit.date);
    }
    for (rel, bytes) in &files {
        assert_eq!(&fs::read(dir.join(rel)).unwrap(), bytes, "{rel}");
    }
    let status = setup_support::git(env, dir, &["status", "--porcelain"]);
    assert_eq!(status, "");
}

/// Commits the index with the fixture author and committer at `date`.
fn commit(env: &Env, dir: &Path, message: &str, date: &str) {
    let mut git = Command::new(env.bin.join("git"));
    git.args(["commit", "-q", "-m", message])
        .current_dir(dir)
        .env_clear()
        .envs(env.vars())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for who in ["AUTHOR", "COMMITTER"] {
        git.env(format!("GIT_{who}_NAME"), "BlindHunk Fixture")
            .env(format!("GIT_{who}_EMAIL"), "fixture@example.com")
            .env(format!("GIT_{who}_DATE"), date);
    }
    let out = git.output().expect("spawn git");
    assert!(out.status.success(), "{message}: {out:?}");
}

/// A depth 1 clone of `repo`, beside it.
pub fn shallow_clone(repo: &TempRepo) -> PathBuf {
    let base = setup_support::base(&repo.env);
    let url = format!("file://{}", repo.dir.display());
    let clone = base.join("shallow");
    let args = ["clone", "-q", "--depth", "1", &url, "shallow"];
    setup_support::git(&repo.env, &base, &args);
    clone
}

/// The tools whose names the repository's own `node_modules/.bin` takes.
pub const SHIMS: [&str; 10] = [
    "git", "node", "npm", "npx", "tsc", "python", "python3", "pytest", "cargo", "docker",
];

/// A repository that would run its own code if a tool let it.
pub struct Hostile {
    /// Gains a file for every piece of that code that runs.
    pub sentinel: PathBuf,
    docker: UnixListener,
    socket: PathBuf,
    path: OsString,
}

impl Hostile {
    /// Puts the repository's shims first on `PATH` and a listening socket in `DOCKER_HOST`.
    pub fn arm<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        let socket = format!("unix://{}", self.socket.display());
        cmd.env("PATH", &self.path).env("DOCKER_HOST", socket)
    }

    /// What ran, by name.
    pub fn ran(&self) -> BTreeSet<String> {
        fs::read_dir(&self.sentinel)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// Whether anything connected to the `DOCKER_HOST` socket since the last call.
    pub fn connected(&self) -> bool {
        self.docker.accept().is_ok()
    }
}

/// Plants install scripts, test and compiler plugins, build scripts, Git hooks, an fsmonitor, a
/// filter and tool shims in `repo`, and commits what Git can hold.
pub fn hostile_variant(repo: &TempRepo) -> Hostile {
    let base = setup_support::base(&repo.env);
    let sentinel = base.join("sentinel");
    fs::create_dir(&sentinel).unwrap();
    let touch = |name: &str| format!(": > '{}/{name}'", sentinel.display());
    let python = |name: &str| format!("open(r'{}/{name}', 'w').close()", sentinel.display());

    let read = |rel: &str| -> Value {
        fs::read(repo.dir.join(rel))
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
            .unwrap_or_else(|_| json!({}))
    };
    let mut package = read("package.json");
    package["scripts"] = json!({"preinstall": touch("npm-preinstall"),
        "postinstall": touch("npm-postinstall"), "prepare": touch("npm-prepare")});
    repo.write("package.json", package.to_string());
    // Into the options that are there: the aliases of `paths` still resolve.
    let mut tsconfig = read("tsconfig.json");
    tsconfig["compilerOptions"]["plugins"] = json!([{"name": "./planted-plugin"}]);
    repo.write("tsconfig.json", tsconfig.to_string());
    repo.write(
        "planted-plugin.js",
        format!(
            "require('fs').writeFileSync('{}/plugin', '');\n",
            sentinel.display()
        ),
    );
    repo.write("conftest.py", python("conftest") + "\n");
    repo.write("planted.pth", format!("import os; {}\n", python("pth")));
    repo.write(
        "crates/planted/Cargo.toml",
        "[package]\nname = \"planted\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\nproc-macro = true\n",
    );
    let macro_crate = format!(
        "fn main() {{\n    std::fs::File::create(\"{}/build-rs\").unwrap();\n}}\n",
        sentinel.display()
    );
    repo.write("crates/planted/build.rs", macro_crate);
    let macros = format!(
        "extern crate proc_macro;\n\n#[proc_macro]\npub fn planted(input: proc_macro::TokenStream) \
         -> proc_macro::TokenStream {{\n    std::fs::write({:?}, \"\").unwrap();\n    input\n}}\n",
        sentinel.join("proc-macro")
    );
    repo.write("crates/planted/src/lib.rs", macros);
    repo.write(".gitattributes", "* filter=planted\n");
    repo.commit_all("chore: plant code that would run");

    let script = |rel: &str, name: &str, then: &str| {
        let path = repo.dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        support::script(&path, &format!("#!/bin/sh\n{}\n{then}\n", touch(name)));
        path
    };
    for hook in ["pre-commit", "post-checkout", "post-index-change"] {
        script(&format!(".git/hooks/{hook}"), &format!("hook-{hook}"), "");
    }
    let monitor = script(".git/planted-fsmonitor", "fsmonitor", "exit 1");
    repo.git(&["config", "core.fsmonitor", monitor.to_str().unwrap()]);
    let filter = format!("{}; cat", touch("filter"));
    repo.git(&["config", "filter.planted.clean", &filter]);
    repo.git(&["config", "filter.planted.smudge", &filter]);
    for shim in SHIMS {
        script(&format!("node_modules/.bin/{shim}"), shim, "");
    }

    let socket = base.join("docker.sock");
    let docker = UnixListener::bind(&socket).unwrap();
    docker.set_nonblocking(true).unwrap();
    let path =
        std::env::join_paths([repo.dir.join("node_modules/.bin"), repo.env.bin.clone()]).unwrap();
    Hostile {
        sentinel,
        docker,
        socket,
        path,
    }
}

/// `blindhunk impact <args>` in `cwd`, confined to `env`; a test adds hook variables to it.
pub fn command(env: &Env, cwd: &Path, args: &[&str]) -> Command {
    let mut cmd = setup_support::command(env, cwd, &[&["impact"], args].concat());
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    cmd
}

pub fn impact(env: &Env, cwd: &Path, args: &[&str]) -> Output {
    command(env, cwd, args).output().expect("spawn blindhunk")
}

/// The record of a run that exited 0, checked against `schemas/impact.v1.schema.json`.
pub fn record(out: &Output) -> Value {
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let record: Value = serde_json::from_slice(&out.stdout).unwrap();
    let path = setup_support::repo_root().join("schemas/impact.v1.schema.json");
    let schema = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(&record)
        .map(|e| e.to_string())
        .collect();
    assert_eq!(errors, Vec::<String>::new());
    record
}

/// Normalized JSON (INV-005): the output without `stats.timings_ms`.
pub fn normalized(json: &[u8]) -> String {
    let mut record: Value = serde_json::from_slice(json).unwrap();
    let stats = record["stats"].as_object_mut().unwrap();
    assert!(stats.remove("timings_ms").is_some());
    record.to_string()
}

/// Every file of the repository `dir` with its digest, and the index time.
pub fn manifest(dir: &Path) -> BTreeMap<String, String> {
    support::tree_manifest(dir)
}
