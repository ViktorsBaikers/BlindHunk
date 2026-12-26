#![cfg_attr(not(test), deny(clippy::unwrap_used))]
//! BlindHunk project graph: model v1, the `impact.v1` record and the queries behind
//! `blindhunk impact`. Nothing here starts a process or opens a connection.

pub mod build;
pub mod context;
pub mod embed;
pub mod extract;
pub mod fs;
pub mod history;
pub mod missed;
pub mod model;
pub mod observe;
pub mod owners;
pub mod packages;
pub mod query;
pub mod record;
pub mod resolve;
pub mod reuse;

use std::fmt;
use std::path::PathBuf;

use blindhunk_repo::git::GitError;
use blindhunk_repo::snapshot::SnapshotError;
use blindhunk_repo::store::StoreError;

/// One symbol that a `--symbol` lookup matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolMatch {
    pub id: String,
    pub path: String,
}

#[derive(Debug)]
pub enum GraphError {
    /// What is not built yet: `blindhunk impact`, `--query context`.
    NotBuilt(&'static str),
    SymbolNotFound {
        symbol: String,
        nearest: Vec<String>,
    },
    SymbolAmbiguous {
        symbol: String,
        matches: Vec<SymbolMatch>,
    },
    /// Why the cursor does not fit this query and snapshot.
    InvalidCursor(&'static str),
    InvalidArgument(String),
    TierForbidsExecution,
    /// Names the key and line.
    ConfigInvalid(String),
    /// The model file that is missing.
    EmbeddingUnavailable(PathBuf),
    Snapshot(SnapshotError),
    Store(StoreError),
    Git(GitError),
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotBuilt(what) => write!(f, "`{what}` is not built yet"),
            Self::SymbolNotFound { symbol, .. } => write!(f, "no symbol is named `{symbol}`"),
            Self::SymbolAmbiguous { symbol, matches } => {
                write!(f, "`{symbol}` names {} symbols", matches.len())
            }
            Self::InvalidCursor(why) => write!(f, "invalid cursor: {why}"),
            Self::InvalidArgument(message) | Self::ConfigInvalid(message) => f.write_str(message),
            Self::TierForbidsExecution => f.write_str("`--observe` cannot run at tier `inspect`"),
            Self::EmbeddingUnavailable(path) => {
                write!(f, "the embedding model `{}` is missing", path.display())
            }
            Self::Snapshot(e) => e.fmt(f),
            Self::Store(e) => e.fmt(f),
            Self::Git(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for GraphError {}

impl From<SnapshotError> for GraphError {
    fn from(e: SnapshotError) -> Self {
        Self::Snapshot(e)
    }
}

impl From<StoreError> for GraphError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<GitError> for GraphError {
    fn from(e: GitError) -> Self {
        Self::Git(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_say_their_cause() {
        let (errors, texts): (Vec<GraphError>, Vec<&str>) = [
            (
                GraphError::EmbeddingUnavailable("/no/model".into()),
                "the embedding model `/no/model` is missing",
            ),
            (
                GraphError::ConfigInvalid("`k`, line 3".into()),
                "`k`, line 3",
            ),
            (GraphError::InvalidArgument("why".into()), "why"),
            (
                GraphError::InvalidCursor("checksum"),
                "invalid cursor: checksum",
            ),
            (
                GraphError::TierForbidsExecution,
                "`--observe` cannot run at tier `inspect`",
            ),
        ]
        .into_iter()
        .unzip();
        let said: Vec<String> = errors.iter().map(ToString::to_string).collect();
        assert_eq!(said, texts);
    }
}
