use blindhunk_runner::env::{child_env, ci_token_present, is_denied};
use blindhunk_runner::execute;
use blindhunk_runner::outcome::{Backend, RefusalCode, RunResult, Termination};
use blindhunk_runner::plan::platform::{Support, support};
use blindhunk_runner::plan::{
    Arg, Caps, Context, DockerCli, ImageRef, Plan, PlanKind, RunnerMapping, Tier,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const CASE_ENV: &str = "BH_PLAN_CASE";

/// Runs `case` in a child test process whose spawn log is a temp file, so the process env of this
/// binary stays untouched; the log must stay empty.
fn logged(name: &str, case: impl FnOnce()) {
    if std::env::var_os(CASE_ENV).is_some() {
        return case();
    }
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join("spawn.log");
    let out = Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture"])
        .env(CASE_ENV, "1")
        .env("HOME", home.path())
        .env("BLINDHUNK_HOME", home.path())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("BLINDHUNK_TEST_SPAWN_LOG", &log)
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 passed"), "case did not run: {text}");
    // The spawn log is only written when the `test-hooks` feature compiles the hook in.
    #[cfg(feature = "test-hooks")]
    assert_eq!(
        std::fs::read_to_string(&log).unwrap_or_default(),
        "",
        "spawn log"
    );
    #[cfg(not(feature = "test-hooks"))]
    let _ = log;
}

fn plan(tier: Tier) -> Plan {
    Plan {
        kind: PlanKind::Run,
        tier,
        mapping: RunnerMapping {
            id: "python-pytest".into(),
            program: "python".into(),
            image: Some(ImageRef(
                "docker.io/library/python:3.13-slim@sha256:00".into(),
            )),
            deps: None,
            remedy: "blindhunk demo prepare --runtime python --apply".into(),
        },
        argv: vec![Arg::Lit("python".into()), Arg::Lit("-m".into())],
        cwd: PathBuf::new(),
        inputs: Vec::new(),
        env: Vec::new(),
        caps: Caps::default(),
        artifacts: Vec::new(),
        untrusted_candidate: false,
    }
}

fn ctx(temp: &Path, os: &str, parent: &[(&str, &str)]) -> Context {
    Context {
        parent_env: parent
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        temp_root: temp.to_path_buf(),
        os: os.into(),
        docker: DockerCli {
            program: "/nonexistent/docker".into(),
            env: Vec::new(),
            limit: Context::default().docker.limit,
        },
        ..Context::default()
    }
}

fn refusal(result: &RunResult) -> &blindhunk_runner::outcome::Refusal {
    let Termination::Refused(r) = &result.termination else {
        panic!("not refused: {:?}", result.termination)
    };
    assert_eq!(result.execution.refusals, std::slice::from_ref(r));
    assert!(result.stdout.is_empty() && result.stderr.is_empty());
    r
}

fn empty(dir: &Path) {
    assert_eq!(
        std::fs::read_dir(dir).unwrap().count(),
        0,
        "temp root touched"
    );
}

#[test]
fn inspect_tier_refuses_execution_and_runs_nothing() {
    logged("inspect_tier_refuses_execution_and_runs_nothing", || {
        let temp = tempfile::tempdir().unwrap();
        let mut p = plan(Tier::Inspect);
        p.untrusted_candidate = true;
        let result = execute(&p, &ctx(temp.path(), "linux", &[]));
        let r = refusal(&result);
        assert_eq!(r.code, RefusalCode::TierForbidsExecution);
        assert!(r.remedy.contains("trusted-local"), "{}", r.remedy);
        assert_eq!(result.execution.image, None);
        assert_eq!(result.execution.tier, Tier::Inspect);
        empty(temp.path());
    });
}

#[test]
fn unapproved_executable_is_runner_not_approved() {
    logged("unapproved_executable_is_runner_not_approved", || {
        let temp = tempfile::tempdir().unwrap();
        let mut cases = Vec::new();
        for argv in [
            vec![Arg::Lit("/bin/sh".into()), Arg::Lit("-c".into())],
            vec![Arg::Work {
                prefix: String::new(),
                rel: "python".into(),
            }],
            Vec::new(),
        ] {
            let mut p = plan(Tier::TrustedLocal);
            p.argv = argv;
            cases.push(p);
        }
        for p in cases {
            let result = execute(&p, &ctx(temp.path(), "linux", &[]));
            assert_eq!(refusal(&result).code, RefusalCode::RunnerNotApproved);
            assert!(refusal(&result).remedy.contains("python"));
        }
        empty(temp.path());
    });
}

#[test]
fn tool_derived_argv_is_runner_not_approved() {
    logged("tool_derived_argv_is_runner_not_approved", || {
        let temp = tempfile::tempdir().unwrap();
        for tier in [Tier::TrustedLocal, Tier::Isolated] {
            let mut p = plan(tier);
            p.argv.push(Arg::FromTool("--rootdir=/tmp".into()));
            let result = execute(&p, &ctx(temp.path(), "linux", &[]));
            assert_eq!(refusal(&result).code, RefusalCode::RunnerNotApproved);
        }
        empty(temp.path());
    });
}

#[test]
fn untrusted_candidate_requires_isolated_with_ci_token_diagnostic() {
    logged(
        "untrusted_candidate_requires_isolated_with_ci_token_diagnostic",
        || {
            let temp = tempfile::tempdir().unwrap();
            let mut p = plan(Tier::TrustedLocal);
            p.untrusted_candidate = true;
            let result = execute(&p, &ctx(temp.path(), "linux", &[("PATH", "/usr/bin")]));
            let r = refusal(&result);
            assert_eq!(r.code, RefusalCode::IsolationRequired);
            assert_eq!(r.remedy, "rerun with --tier isolated");
            assert!(r.diagnostics.is_empty());

            let result = execute(&p, &ctx(temp.path(), "linux", &[("GITHUB_TOKEN", "x")]));
            let r = refusal(&result);
            assert_eq!(r.code, RefusalCode::IsolationRequired);
            assert_eq!(r.diagnostics, ["ci_token_present"]);

            // The tier check is not what stops an isolated candidate: it reaches the real capability check, which refuses a missing docker.
            p.tier = Tier::Isolated;
            let result = execute(&p, &ctx(temp.path(), "linux", &[("GITHUB_TOKEN", "x")]));
            assert_eq!(refusal(&result).code, RefusalCode::IsolationUnavailable);
            assert_eq!(result.execution.backend, Backend::Docker);
            assert!(result.execution.image.is_some());

            // The isolation requirement is checked before the platform, on every OS.
            p.tier = Tier::TrustedLocal;
            for os in ["macos", "windows"] {
                let result = execute(&p, &ctx(temp.path(), os, &[]));
                assert_eq!(
                    refusal(&result).code,
                    RefusalCode::IsolationRequired,
                    "{os}"
                );
            }

            // First failure wins: an unapproved argv is reported before the isolation requirement.
            p.tier = Tier::TrustedLocal;
            p.argv = vec![Arg::Lit("sh".into())];
            let result = execute(&p, &ctx(temp.path(), "linux", &[]));
            assert_eq!(refusal(&result).code, RefusalCode::RunnerNotApproved);
            empty(temp.path());
        },
    );
}

#[test]
fn prepare_plans_run_only_at_isolated() {
    logged("prepare_plans_run_only_at_isolated", || {
        let temp = tempfile::tempdir().unwrap();
        let mut p = plan(Tier::TrustedLocal);
        p.kind = PlanKind::Prepare;
        let result = execute(&p, &ctx(temp.path(), "linux", &[("GITHUB_TOKEN", "x")]));
        let r = refusal(&result);
        assert_eq!(r.code, RefusalCode::IsolationRequired);
        assert_eq!(r.remedy, "rerun with --tier isolated");
        assert_eq!(r.diagnostics, ["prepare runs only at isolated"]);
        assert_eq!(result.execution.image, None);

        p.untrusted_candidate = true;
        let result = execute(&p, &ctx(temp.path(), "linux", &[("GITHUB_TOKEN", "x")]));
        assert_eq!(
            refusal(&result).diagnostics,
            ["prepare runs only at isolated", "ci_token_present"]
        );

        p.tier = Tier::Isolated;
        let result = execute(&p, &ctx(temp.path(), "linux", &[]));
        assert_eq!(refusal(&result).code, RefusalCode::IsolationUnavailable);
        empty(temp.path());
    });
}

#[test]
fn default_docker_env_is_the_control_allowlist() {
    let docker = Context::default().docker;
    let allowed = [
        "PATH",
        "HOME",
        "DOCKER_CONFIG",
        "DOCKER_CONTEXT",
        "DOCKER_HOST",
        "DOCKER_TLS_VERIFY",
        "DOCKER_CERT_PATH",
        "XDG_RUNTIME_DIR",
    ];
    assert!(
        docker
            .env
            .iter()
            .all(|(k, _)| allowed.contains(&k.as_str())),
        "{:?}",
        docker.env
    );
    assert!(
        docker.env.iter().any(|(k, _)| k == "PATH"),
        "PATH comes from the parent env"
    );
}

#[test]
fn unsupported_platform_is_refused_before_the_backend() {
    logged("unsupported_platform_is_refused_before_the_backend", || {
        let temp = tempfile::tempdir().unwrap();
        for (os, tier) in [("macos", Tier::Isolated), ("windows", Tier::TrustedLocal)] {
            let result = execute(&plan(tier), &ctx(temp.path(), os, &[]));
            let r = refusal(&result);
            assert_eq!(r.code, RefusalCode::UnsupportedPlatform);
            assert!(r.diagnostics.is_empty(), "{r:?}");
        }
        empty(temp.path());
    });
}

#[test]
fn deny_set_covers_req016_names_and_patterns() {
    let denied = [
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
        "ACTIONS_ID_TOKEN_REQUEST_URL",
        "ACTIONS_RUNTIME_TOKEN",
        "CI_JOB_TOKEN",
        "CI_JOB_JWT",
        "CI_JOB_JWT_V2",
        "BUILDKITE_AGENT_ACCESS_TOKEN",
        "CIRCLE_TOKEN",
        "SYSTEM_ACCESSTOKEN",
        "NPM_TOKEN",
        "MY_SECRET",
        "APP_SECRET_KEY",
        "DB_PASSWORD",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_PROFILE",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "AZURE_CLIENT_ID",
        "SSH_AUTH_SOCK",
        "DOCKER_HOST",
        "DOCKER_TLS_VERIFY",
        "DOCKER_CERT_PATH",
        "DOCKER_CONFIG",
        "DOCKER_CONTEXT",
        "CONTAINER_HOST",
        "docker_config",
        "github_token",
        "ssh_auth_sock",
        "docker_host",
    ];
    for name in denied {
        assert!(is_denied(name), "{name}");
    }
    for name in [
        "PATH",
        "LANG",
        "TOKEN",
        "TOKENS",
        "PASSWORD",
        "CI",
        "PYTHONHASHSEED",
        "SECRET",
    ] {
        assert!(!is_denied(name), "{name}");
    }

    let plan_env: Vec<(String, String)> = denied
        .iter()
        .chain(&["PYTHONHASHSEED", "HOME", "XDG_CACHE_HOME"])
        .map(|n| (n.to_string(), "sentinel-value".to_string()))
        .collect();
    let scratch = Path::new("/scratch");
    let env = child_env(&plan_env, scratch);
    let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    assert!(denied.iter().all(|n| !names.contains(n)), "{names:?}");
    assert!(
        env.iter()
            .all(|(k, v)| k == "PYTHONHASHSEED" || !v.contains("sentinel")),
        "{env:?}"
    );
    let get = |n: &str| env.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
    assert_eq!(get("PYTHONHASHSEED"), Some("sentinel-value"));
    assert_eq!(get("HOME"), Some("/scratch/home"));
    assert_eq!(get("TMPDIR"), Some("/scratch/tmp"));
    for (name, dir) in [
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_RUNTIME_DIR", "runtime"),
    ] {
        assert_eq!(
            get(name),
            Some(format!("/scratch/xdg/{dir}").as_str()),
            "{name}"
        );
    }

    let parent = |n: &str| vec![(n.to_string(), "x".to_string())];
    assert!(ci_token_present(&parent("GITHUB_TOKEN")));
    assert!(ci_token_present(&parent("AWS_REGION")));
    assert!(!ci_token_present(&parent("SSH_AUTH_SOCK")));
    assert!(!ci_token_present(&parent("PATH")));
}

#[test]
fn platform_support_table() {
    use Support::{Degraded, Supported, Unsupported};
    for tier in [Tier::TrustedLocal, Tier::Isolated] {
        assert_eq!(support("linux", tier), Supported);
        assert_eq!(support("windows", tier), Unsupported);
        assert_eq!(support("freebsd", tier), Unsupported);
    }
    assert_eq!(support("macos", Tier::TrustedLocal), Degraded);
    assert_eq!(support("macos", Tier::Isolated), Unsupported);
    for os in ["linux", "macos", "windows"] {
        assert_eq!(support(os, Tier::Inspect), Supported, "{os}");
    }
}

#[test]
fn a_cancelled_run_has_four_seconds_to_clean_up_by_default() {
    assert_eq!(Context::default().cancel_cleanup, Duration::from_secs(4));
    assert_eq!(Context::default().docker.limit, Duration::from_secs(30));
}

/// Stable rustdoc ignores the E0603 of the `compile_fail` tests, so the declarations are read.
#[test]
fn the_tier_functions_are_not_public() {
    for source in [
        include_str!("../src/local.rs"),
        include_str!("../src/oci.rs"),
    ] {
        assert!(
            source
                .lines()
                .any(|line| line.starts_with("pub(crate) fn run("))
        );
    }
}

#[test]
fn default_caps_match_dec003() {
    let caps = Caps::default();
    assert_eq!(caps.wall_time, Duration::from_secs(60));
    assert_eq!(caps.cpu_time, Duration::from_secs(60));
    assert_eq!(caps.memory, 2 << 30);
    assert_eq!(caps.processes, 256);
    assert_eq!((caps.stdout, caps.stderr), (1 << 20, 1 << 20));
    assert_eq!(
        (caps.scratch_bytes, caps.scratch_files),
        (256 << 20, 10_000)
    );
    assert_eq!((caps.artifact_count, caps.artifact_bytes), (64, 256 << 20));
    assert_eq!(caps.cpu_rate, None);
}

#[cfg(feature = "test-hooks")]
#[test]
fn spawn_log_hook_appends_one_line_per_record() {
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join("spawn.log");
    if std::env::var_os(CASE_ENV).is_some() {
        blindhunk_runner::audit::record("project", &["python".to_string(), "-m".to_string()]);
        return;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["spawn_log_hook_appends_one_line_per_record", "--exact"])
        .env(CASE_ENV, "1")
        .env("BLINDHUNK_TEST_SPAWN_LOG", &log)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "project python -m\n"
    );
}

/// DEC-040: reading alone would hide that trusted-local code can change the user's files.
#[test]
fn trusted_local_says_outside_paths_are_writable() {
    use blindhunk_runner::outcome::{TRUSTED_LOCAL_NOTE, TRUSTED_LOCAL_RISKS};
    for text in [TRUSTED_LOCAL_NOTE, TRUSTED_LOCAL_RISKS[0]] {
        let limit = "stay readable and writable, with your user's rights";
        assert!(text.contains(limit), "{text}");
    }
}
