//! Which two sides a snapshot compares.

/// Revision selections (SLICE-005) extend this enum; `Worktree` is the default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Selection {
    /// One tree hashed in place; Git is never discovered, even inside a repository.
    Directory,
    /// HEAD tree against the worktree's tracked files.
    #[default]
    Worktree,
    /// HEAD tree against the index.
    Staged,
}
