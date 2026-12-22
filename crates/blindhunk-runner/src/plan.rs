//! The typed plan, its caps and the platform table. Nothing here spawns.

use crate::cancel;
use crate::outcome::RunObserver;
use crate::scratch;
use std::ffi::OsString;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// Runs nothing.
    Inspect,
    /// A process of this user with a sanitized environment; not containment.
    TrustedLocal,
    /// A locked-down container; only a [`PlanKind::Prepare`] plan gets a network.
    Isolated,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inspect => "inspect",
            Self::TrustedLocal => "trusted-local",
            Self::Isolated => "isolated",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanKind {
    /// Runs project code; never gets a network.
    Run,
    /// The one networked plan, isolated only: default bridge network, `mapping.deps` mounted
    /// read-write at `/deps`, `inputs` mounted read-only at `/lock`.
    Prepare,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Arg {
    Lit(String),
    /// Resolves to `<prefix><work dir>/<rel>`.
    Work {
        prefix: String,
        rel: String,
    },
    /// Derived from tool output; always refused.
    FromTool(String),
}

/// `argv` as the child gets it, with its work directory at `work`; `None` when an entry would leave
/// that directory or is tool output.
pub(crate) fn resolve_argv(argv: &[Arg], work: impl Display) -> Option<Vec<String>> {
    argv.iter()
        .map(|arg| match arg {
            Arg::Lit(text) => Some(text.clone()),
            Arg::Work { prefix, rel } if scratch::clean_rel(Path::new(rel)) => {
                Some(format!("{prefix}{work}/{rel}"))
            }
            Arg::Work { .. } | Arg::FromTool(_) => None,
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    /// Work-relative destination.
    pub rel: PathBuf,
    /// The snapshot `source` belongs to; the way to it is the caller's to trust.
    pub root: PathBuf,
    /// A regular file below `root`, with no symlink in any component below it.
    pub source: PathBuf,
}

/// A digest-pinned reference, `docker.io/library/<name>:<tag>@sha256:<digest>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef(pub String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnerMapping {
    pub id: String,
    pub program: String,
    pub image: Option<ImageRef>,
    /// Prepared dependencies: read-only at `/deps` for `Run`, read-write for `Prepare`.
    pub deps: Option<PathBuf>,
    /// The command that fixes an isolated refusal.
    pub remedy: String,
}

/// DEC-003 limits plus the artifact and CPU-rate caps. Which of them a tier enforces is in the
/// result's `execution.caps`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caps {
    pub wall_time: Duration,
    pub cpu_time: Duration,
    pub memory: u64,
    pub processes: u64,
    pub stdout: u64,
    pub stderr: u64,
    pub scratch_bytes: u64,
    pub scratch_files: u64,
    pub artifact_count: u64,
    pub artifact_bytes: u64,
    /// CPUs an isolated run may use. `None` is two, or the Docker host's count when it has fewer.
    pub cpu_rate: Option<u64>,
}

pub(crate) const DEFAULT_CPU_RATE: u64 = 2;

impl Caps {
    pub(crate) fn cpu_rate_in_force(&self) -> u64 {
        self.cpu_rate.unwrap_or(DEFAULT_CPU_RATE)
    }
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            wall_time: Duration::from_secs(60),
            cpu_time: Duration::from_secs(60),
            memory: 2 << 30,
            processes: 256,
            stdout: 1 << 20,
            stderr: 1 << 20,
            scratch_bytes: 256 << 20,
            scratch_files: 10_000,
            artifact_count: 64,
            artifact_bytes: 256 << 20,
            cpu_rate: None,
        }
    }
}

/// One program run. `argv[0]` must be the literal `mapping.program`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub kind: PlanKind,
    pub tier: Tier,
    pub mapping: RunnerMapping,
    pub argv: Vec<Arg>,
    /// Relative to the work directory.
    pub cwd: PathBuf,
    pub inputs: Vec<Input>,
    /// Explicit allowlist with values; denied names are dropped (`env::child_env`).
    pub env: Vec<(String, String)>,
    pub caps: Caps,
    /// Work-relative files to collect after the run.
    pub artifacts: Vec<PathBuf>,
    pub untrusted_candidate: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockerCli {
    pub program: PathBuf,
    /// The complete environment of every docker call; nothing else is forwarded.
    pub env: Vec<(String, String)>,
    /// How long one setup or cleanup call may take before its client is killed. A longer value
    /// lets a stalled daemon hold a run that much longer; a shorter one fails calls a busy daemon
    /// would have answered, and may leave containers.
    pub limit: Duration,
}

/// Everything the runner reads from its surroundings; tests inject each field.
///
/// A caller of [`crate::execute`] that starts from `Context::default()` still has to:
/// - call [`crate::cancel::install`] once, or Ctrl-C ends the process with no cleanup;
/// - set `observer` (a [`crate::journal::Journal`]), or a crashed run is never recovered;
/// - keep `temp_root` an existing absolute directory, which at `isolated` the Docker daemon sees
///   under the same path;
/// - give every run its own `run_id` (letters, digits, `_.-`, at most 64,
///   starting with a letter or digit): containers and journal entries are found by it.
pub struct Context {
    pub parent_env: Vec<(String, String)>,
    pub temp_root: PathBuf,
    /// `std::env::consts::OS` by default.
    pub os: String,
    pub docker: DockerCli,
    pub cgroup_root: PathBuf,
    pub proc_root: PathBuf,
    pub cancel: Arc<dyn Fn() -> bool + Send + Sync>,
    /// How long the cleanup calls have, together, after a cancel, the wall time, a cap or a cap
    /// that could not be measured (REQ-007).
    /// Only the isolated tier uses it; a longer value gives up the 5 s promise, a shorter one may
    /// leave containers to the next start.
    pub cancel_cleanup: Duration,
    pub observer: Option<Arc<dyn RunObserver>>,
    pub run_id: String,
}

impl Default for Context {
    fn default() -> Self {
        let parent_env = decode_env(std::env::vars_os());
        Self {
            docker: DockerCli {
                program: "docker".into(),
                env: docker_env(&parent_env),
                limit: Duration::from_secs(30),
            },
            parent_env,
            temp_root: std::env::temp_dir(),
            os: std::env::consts::OS.into(),
            cgroup_root: "/sys/fs/cgroup".into(),
            proc_root: "/proc".into(),
            cancel: Arc::new(cancel::requested),
            cancel_cleanup: Duration::from_secs(4),
            observer: None,
            run_id: new_run_id(),
        }
    }
}

/// Names are kept even when not UTF-8 (decoded lossily) so `ci_token_present` still sees them.
fn decode_env(vars: impl Iterator<Item = (OsString, OsString)>) -> Vec<(String, String)> {
    vars.map(|(k, v)| {
        (
            k.to_string_lossy().into_owned(),
            v.to_string_lossy().into_owned(),
        )
    })
    .collect()
}

const DOCKER_ENV: [&str; 8] = [
    "PATH",
    "HOME",
    "DOCKER_CONFIG",
    "DOCKER_CONTEXT",
    "DOCKER_HOST",
    "DOCKER_TLS_VERIFY",
    "DOCKER_CERT_PATH",
    "XDG_RUNTIME_DIR",
];

fn docker_env(parent_env: &[(String, String)]) -> Vec<(String, String)> {
    let kept = |(name, _): &&(String, String)| DOCKER_ENV.contains(&name.as_str());
    parent_env.iter().filter(kept).cloned().collect()
}

fn new_run_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    format!("run-{:016x}", hasher.finish())
}

pub mod platform {
    use super::Tier;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Support {
        Supported,
        /// Runs with weaker enforcement, recorded as `not_enforced` caps.
        Degraded,
        Unsupported,
    }

    /// `os` is a `std::env::consts::OS` value; `inspect` runs nothing, so every OS supports it.
    pub fn support(os: &str, tier: Tier) -> Support {
        match (os, tier) {
            (_, Tier::Inspect) | ("linux", _) => Support::Supported,
            ("macos", Tier::TrustedLocal) => Support::Degraded,
            _ => Support::Unsupported,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn non_utf8_env_entries_are_kept_lossily() {
        let value = OsString::from_vec(vec![b'a', 0xff]);
        let name = OsString::from_vec(b"GITHUB_TOKEN".to_vec());
        let env = decode_env([(name, value)].into_iter());
        assert_eq!(env, [("GITHUB_TOKEN".to_string(), "a\u{fffd}".to_string())]);
        assert!(crate::env::ci_token_present(&env));
        let all: Vec<_> = DOCKER_ENV
            .iter()
            .map(|n| (n.to_string(), "x".into()))
            .collect();
        let mut with_other = all.clone();
        with_other.push(("GITHUB_TOKEN".into(), "t".into()));
        assert_eq!(docker_env(&with_other), all);
        let tls = [("DOCKER_TLS_VERIFY", "1"), ("DOCKER_CERT_PATH", "/certs")];
        let tls = tls.map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(docker_env(&tls), tls);
    }
}
