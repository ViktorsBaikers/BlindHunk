//! `blindhunk impact`: the flag rules, the selection and the graph errors as CLI errors.

mod compare;
mod embed;
mod observe;
mod render;

use std::io::Write;

use blindhunk_graph::GraphError;
use blindhunk_repo::snapshot::{Query, SnapshotError};
use serde_json::{Value, json};

use crate::cli::{CliError, ErrorCode, ImpactArgs, QueryArg};

pub fn execute(
    args: &ImpactArgs,
    _out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8, CliError> {
    check(args)?;
    selection(args).validate()?;
    Err(GraphError::NotBuilt("blindhunk impact").into())
}

/// The rules between flags that clap cannot name a fix for.
fn check(args: &ImpactArgs) -> Result<(), CliError> {
    let refuse = |code, message| Err(CliError::new(code, message));
    if args.compare && args.query != Some(QueryArg::Reuse) {
        return refuse(
            ErrorCode::ConflictingArguments,
            "`--compare` needs `--query reuse`",
        );
    }
    if args.tier.is_some() && !args.observe && !args.compare {
        return refuse(
            ErrorCode::InvalidArgument,
            "nothing runs at a tier: add `--observe` or `--compare`, or drop `--tier`",
        );
    }
    if args.query == Some(QueryArg::Context) && args.symbol.is_none() && args.paths.is_empty() {
        return refuse(
            ErrorCode::InvalidArgument,
            "`--query context` needs a target: pass `--symbol` or `--paths`",
        );
    }
    Ok(())
}

/// The snapshot selection. `--paths` is no part of it: the snapshot covers the whole root.
fn selection(args: &ImpactArgs) -> Query {
    Query {
        staged: args.staged,
        base: args.base.clone(),
        head: args.head.clone(),
        merge_base: args.merge_base,
        commit: args.commit.clone(),
        include_untracked: args.include_untracked,
        ..Query::default()
    }
}

impl From<GraphError> for CliError {
    fn from(error: GraphError) -> Self {
        let message = error.to_string();
        let detailed = |code, message, details: Value| {
            let mut error = CliError::new(code, message);
            error.details = Some(Box::new(details));
            error
        };
        let code = match error {
            GraphError::Snapshot(e) => return e.into(),
            GraphError::Store(e) => return e.into(),
            GraphError::Git(e) => return SnapshotError::Git(e).into(),
            GraphError::SymbolNotFound { nearest, .. } => {
                let details = json!({"nearest": nearest});
                return detailed(ErrorCode::SymbolNotFound, message, details);
            }
            GraphError::SymbolAmbiguous { matches, .. } => {
                let matches: Vec<Value> = matches
                    .into_iter()
                    .map(|m| json!({"id": m.id, "path": m.path}))
                    .collect();
                let details = json!({"matches": matches});
                return detailed(ErrorCode::SymbolAmbiguous, message, details);
            }
            GraphError::NotBuilt(_) | GraphError::InvalidArgument(_) => ErrorCode::InvalidArgument,
            GraphError::InvalidCursor(_) => ErrorCode::InvalidCursor,
            GraphError::TierForbidsExecution => ErrorCode::TierForbidsExecution,
            GraphError::ConfigInvalid(_) => ErrorCode::ConfigInvalid,
            GraphError::EmbeddingUnavailable(_) => ErrorCode::EmbeddingUnavailable,
        };
        CliError::new(code, message)
    }
}
