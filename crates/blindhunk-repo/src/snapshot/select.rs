//! Which two sides a snapshot compares, and the refusals that keep a selection honest.

use std::fmt;

/// `Worktree` is the default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Selection {
    /// One tree hashed in place; Git is never discovered, even inside a repository.
    Directory,
    /// HEAD tree against the worktree's tracked files.
    #[default]
    Worktree,
    /// HEAD tree against the index.
    Staged,
    /// Any flag combination of `blindhunk snapshot` inside a Git work tree.
    Query(Query),
}

/// The flags of one request. Revisions are the user's own words: they reach Git only as the
/// operand of a wrapper that puts `--end-of-options` in front.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub staged: bool,
    pub base: Option<String>,
    pub head: Option<String>,
    pub merge_base: bool,
    pub commit: Option<String>,
    pub task_start: Option<String>,
    pub capture_task_start: bool,
    pub include_untracked: bool,
    /// Prefixes as given; `validate` normalizes them.
    pub paths: Vec<String>,
}

/// An invocation the selection rules refuse (CLI exit 3); there is never a fallback base.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Conflicting(&'static str, &'static str),
    InvalidArgument(String),
    InvalidRevision(String),
    /// Git resolves `rev` and warns that another commit may be meant; with its words.
    WarnedRevision {
        rev: String,
        said: String,
    },
    /// `HEAD` names no commit although its branch is not unborn; with Git's message, if it gave
    /// one.
    DamagedHead(Option<String>),
    MissingMergeBase {
        base: String,
        head: String,
    },
    ShallowHistory(String),
    UnknownTaskStart {
        id: String,
        known: Vec<String>,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflicting(a, b) => write!(f, "{a} cannot be combined with {b}"),
            Self::InvalidArgument(m) => f.write_str(m),
            Self::InvalidRevision(r) => write!(f, "`{r}` does not name a commit"),
            Self::WarnedRevision { rev, said } => {
                write!(
                    f,
                    "git may not answer `{rev}` with the commit you mean; {said}"
                )
            }
            Self::DamagedHead(said) => {
                f.write_str(
                    "`HEAD` does not name a commit: it, its branch or the commit it names is damaged",
                )?;
                said.iter().try_for_each(|s| write!(f, "; {s}"))
            }
            Self::MissingMergeBase { base, head } => {
                write!(f, "`{base}` and `{head}` have no merge base")
            }
            Self::ShallowHistory(r) => {
                write!(f, "the history of `{r}` is cut off in this shallow clone")
            }
            Self::UnknownTaskStart { id, .. } => {
                write!(f, "no task start `{id}` was captured in this worktree")
            }
        }
    }
}

impl std::error::Error for Refusal {}

/// Flag pairs that cannot be combined, in the order they are reported.
fn conflicts() -> Vec<(&'static str, &'static str)> {
    let mut pairs = vec![
        ("--staged", "--head"),
        ("--staged", "--commit"),
        ("--commit", "--base"),
        ("--commit", "--head"),
        ("--commit", "--merge-base"),
        ("--include-untracked", "--head"),
        ("--include-untracked", "--commit"),
        ("--include-untracked", "--staged"),
    ];
    for task in ["--task-start", "--capture-task-start"] {
        for flag in ["--base", "--head", "--merge-base", "--commit", "--staged"] {
            pairs.push((task, flag));
        }
    }
    pairs.push(("--capture-task-start", "--task-start"));
    pairs
}

/// One path prefix: relative, no `..`, no NUL; `.` and empty segments dropped.
fn normalize(path: &str) -> Result<String, Refusal> {
    let bad = |why: &str| Refusal::InvalidArgument(format!("--paths {path:?} is {why}"));
    if path.contains('\0') {
        return Err(bad("not a valid path (NUL byte)"));
    }
    if path.starts_with('/') {
        return Err(bad("absolute; give a path relative to the repository root"));
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(bad("outside the repository (`..`)")),
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(bad("empty; name a file or directory"));
    }
    Ok(parts.join("/"))
}

/// Byte-exact: `src` selects `src` and `src/...`, never `srcx` or `Src`.
pub(crate) fn in_scope(prefixes: &[String], path: &str) -> bool {
    prefixes.is_empty()
        || prefixes.iter().any(|p| {
            path == p
                || path
                    .strip_prefix(p.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

impl Query {
    fn present(&self, flag: &str) -> bool {
        match flag {
            "--staged" => self.staged,
            "--base" => self.base.is_some(),
            "--head" => self.head.is_some(),
            "--merge-base" => self.merge_base,
            "--commit" => self.commit.is_some(),
            "--task-start" => self.task_start.is_some(),
            "--capture-task-start" => self.capture_task_start,
            "--include-untracked" => self.include_untracked,
            _ => false,
        }
    }

    /// The first flag that needs a Git work tree: a revision or a task start cannot be answered by
    /// a plain directory.
    pub(crate) fn git_only_flag(&self) -> Option<&'static str> {
        [
            "--base",
            "--head",
            "--merge-base",
            "--commit",
            "--task-start",
            "--capture-task-start",
        ]
        .into_iter()
        .find(|flag| self.present(flag))
    }

    /// Refuses conflicting or incomplete flags before anything is resolved; the result carries
    /// the normalized, sorted `paths`. Idempotent.
    pub fn validate(mut self) -> Result<Self, Refusal> {
        if let Some((a, b)) = conflicts()
            .into_iter()
            .find(|(a, b)| self.present(a) && self.present(b))
        {
            return Err(Refusal::Conflicting(a, b));
        }
        if self.merge_base && self.base.is_none() {
            return Err(Refusal::InvalidArgument(
                "--merge-base needs --base to say what to find the merge base with".into(),
            ));
        }
        if self.head.is_some() && self.base.is_none() {
            return Err(Refusal::InvalidArgument(
                "--head needs --base; there is no default base to compare it with".into(),
            ));
        }
        for rev in [&self.base, &self.head, &self.commit].into_iter().flatten() {
            if rev.contains('\0') {
                return Err(Refusal::InvalidArgument(
                    "a revision cannot contain a NUL byte".into(),
                ));
            }
        }
        self.paths = self
            .paths
            .iter()
            .map(|p| normalize(p))
            .collect::<Result<Vec<_>, _>>()?;
        self.paths.sort();
        self.paths.dedup();
        Ok(self)
    }
}

impl Selection {
    /// The validated request for a Git work tree; `None` for `Directory`.
    pub(crate) fn query(&self) -> Result<Option<Query>, Refusal> {
        let query = match self {
            Self::Directory => return Ok(None),
            Self::Worktree => Query::default(),
            Self::Staged => Query {
                staged: true,
                ..Query::default()
            },
            Self::Query(q) => q.clone(),
        };
        query.validate().map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(f: impl FnOnce(&mut Query)) -> Query {
        let mut q = Query::default();
        f(&mut q);
        q
    }

    #[test]
    fn paths_normalize_and_dedupe() {
        let q = with(|q| q.paths = ["src/", "./src", "b//c", "a"].map(String::from).into());
        assert_eq!(q.validate().unwrap().paths, ["a", "b/c", "src"]);
    }

    #[test]
    fn bad_paths_are_refused() {
        for bad in ["", ".", "./", "/x", "..", "a/../b", "a/..", "a\0b"] {
            let q = with(|q| q.paths = vec![bad.into()]);
            assert!(
                matches!(q.validate(), Err(Refusal::InvalidArgument(_))),
                "{bad:?}"
            );
        }
        assert!(with(|q| q.paths = vec!["v1..2".into()]).validate().is_ok());
    }

    #[test]
    fn scope_is_byte_exact() {
        let p = vec!["src".to_owned()];
        assert!(in_scope(&p, "src"));
        assert!(in_scope(&p, "src/lib.rs"));
        assert!(!in_scope(&p, "srcx/y"));
        assert!(!in_scope(&p, "Src/y"));
        assert!(!in_scope(&p, "sr"));
        assert!(in_scope(&[], "anything"));
    }

    #[test]
    fn conflicts_win_over_incomplete_flags() {
        let q = with(|q| {
            q.staged = true;
            q.head = Some("x".into());
        });
        assert_eq!(
            q.validate(),
            Err(Refusal::Conflicting("--staged", "--head"))
        );
    }
}
