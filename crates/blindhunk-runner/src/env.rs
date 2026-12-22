//! REQ-016 deny set, CI-token detection and the child environment.

use std::collections::BTreeMap;
use std::path::Path;

const TOKEN_NAMES: [&str; 10] = [
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_URL",
    "ACTIONS_RUNTIME_TOKEN",
    "CI_JOB_TOKEN",
    "BUILDKITE_AGENT_ACCESS_TOKEN",
    "CIRCLE_TOKEN",
    "SYSTEM_ACCESSTOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
];
/// Not CI tokens, but each hands the child a way back to the host.
const HOST_ENDPOINTS: [&str; 7] = [
    "SSH_AUTH_SOCK",
    "CONTAINER_HOST",
    "DOCKER_HOST",
    "DOCKER_TLS_VERIFY",
    "DOCKER_CERT_PATH",
    "DOCKER_CONFIG",
    "DOCKER_CONTEXT",
];

/// Names are compared case-insensitively: a lowercase spelling of a secret is still a secret.
fn is_ci_token(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    TOKEN_NAMES.contains(&n.as_str())
        || n.starts_with("CI_JOB_JWT")
        || n.starts_with("AWS_")
        || n.starts_with("AZURE_")
        || n.ends_with("_TOKEN")
        || n.ends_with("_PASSWORD")
        || n.contains("_SECRET")
}

/// True for every name the child must never receive, even when the plan lists it.
pub fn is_denied(name: &str) -> bool {
    is_ci_token(name) || HOST_ENDPOINTS.contains(&name.to_ascii_uppercase().as_str())
}

/// True when the parent environment holds any REQ-016 token name.
pub fn ci_token_present(parent_env: &[(String, String)]) -> bool {
    parent_env.iter().any(|(name, _)| is_ci_token(name))
}

/// The plan's allowlist minus the deny set, with `HOME`, `TMPDIR` and `XDG_*` pointed inside
/// `scratch` (`home`, `tmp`, `xdg/<dir>`). Nothing is read from the parent environment.
pub fn child_env(plan_env: &[(String, String)], scratch: &Path) -> Vec<(String, String)> {
    let mut env: BTreeMap<String, String> = plan_env
        .iter()
        .filter(|(name, _)| !is_denied(name))
        .cloned()
        .collect();
    let at = |rel: &str| scratch.join(rel).to_string_lossy().into_owned();
    for (name, rel) in [
        ("HOME", "home"),
        ("TMPDIR", "tmp"),
        ("XDG_CONFIG_HOME", "xdg/config"),
        ("XDG_CACHE_HOME", "xdg/cache"),
        ("XDG_DATA_HOME", "xdg/data"),
        ("XDG_STATE_HOME", "xdg/state"),
        ("XDG_RUNTIME_DIR", "xdg/runtime"),
    ] {
        env.insert(name.into(), at(rel));
    }
    env.into_iter().collect()
}
