use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;

use blindhunk_core::report::RuntimeKind;
use blindhunk_repo::store::RootError;
use clap::error::{ContextKind, ErrorKind};
use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use serde_json::{Map, Value, json};

use crate::demo::{Options, StageKind};
use crate::fixture::{FixtureError, FixtureErrorKind};
use crate::prepare;
use crate::render::escape;

/// Every invocation error exits with this code.
pub const EXIT_INVALID: u8 = 3;

/// The closed set of `error.code` values; README §Errors documents each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    InvalidArgument,
    UnknownArgument,
    ConflictingArguments,
    InvalidFixture,
    InvalidReplay,
    OutputExists,
    IoError,
    InvalidRevision,
    MissingMergeBase,
    ShallowHistory,
    UnknownTaskStart,
    AmbiguousRoot,
    StoreError,
    StoreBusy,
    GitFailed,
    TierNotApplicable,
}

impl ErrorCode {
    pub const ALL: [Self; 16] = [
        Self::InvalidArgument,
        Self::UnknownArgument,
        Self::ConflictingArguments,
        Self::InvalidFixture,
        Self::InvalidReplay,
        Self::OutputExists,
        Self::IoError,
        Self::InvalidRevision,
        Self::MissingMergeBase,
        Self::ShallowHistory,
        Self::UnknownTaskStart,
        Self::AmbiguousRoot,
        Self::StoreError,
        Self::StoreBusy,
        Self::GitFailed,
        Self::TierNotApplicable,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::UnknownArgument => "unknown_argument",
            Self::ConflictingArguments => "conflicting_arguments",
            Self::InvalidFixture => "invalid_fixture",
            Self::InvalidReplay => "invalid_replay",
            Self::OutputExists => "output_exists",
            Self::IoError => "io_error",
            Self::InvalidRevision => "invalid_revision",
            Self::MissingMergeBase => "missing_merge_base",
            Self::ShallowHistory => "shallow_history",
            Self::UnknownTaskStart => "unknown_task_start",
            Self::AmbiguousRoot => "ambiguous_root",
            Self::StoreError => "store_error",
            Self::StoreBusy => "store_busy",
            Self::GitFailed => "git_failed",
            Self::TierNotApplicable => "tier_not_applicable",
        }
    }

    /// Only a busy store is inconclusive (2); every other invocation error is 3.
    pub fn exit_code(self) -> u8 {
        if self == Self::StoreBusy {
            2
        } else {
            EXIT_INVALID
        }
    }

    /// True only where rerunning the same command later can succeed.
    pub fn retryable(self) -> bool {
        self == Self::StoreBusy
    }

    /// `command` is the failing subcommand when it is not the demo; the remedy names that command.
    fn remedy(self, command: Option<&str>) -> &'static str {
        match (command, self) {
            (
                Some("prepare"),
                Self::InvalidArgument | Self::UnknownArgument | Self::ConflictingArguments,
            ) => "`blindhunk demo prepare --help` lists the accepted values and flags",
            (Some("prepare"), Self::IoError) => {
                "restore the file named in the message or rebuild blindhunk from your checkout, then run `blindhunk demo prepare --runtime python|typescript --apply`"
            }
            (Some("snapshot"), Self::InvalidArgument) => {
                "`blindhunk snapshot --help` lists the accepted values and flags"
            }
            (Some("snapshot"), Self::ConflictingArguments) => {
                "drop one of the conflicting options; see `blindhunk snapshot --help`"
            }
            (Some("snapshot"), Self::IoError) => "check that the path exists and is readable",
            (Some("snapshot"), Self::UnknownTaskStart) => {
                "pick one of the IDs in `details.task_start_ids` and rerun `blindhunk snapshot`"
            }
            (Some("snapshot"), Self::StoreError) => {
                "fix the store path or file named in the message, then rerun `blindhunk snapshot`"
            }
            (Some("snapshot"), Self::StoreBusy) => {
                "retry the `blindhunk snapshot` command when the other blindhunk process using the store has finished"
            }
            (Some("cache"), Self::InvalidArgument) => {
                "`blindhunk cache stats` lists the root IDs and aliases; `blindhunk cache --help` lists the flags"
            }
            (Some("cache"), Self::ConflictingArguments) => {
                "drop one of the conflicting options; see `blindhunk cache --help`"
            }
            (Some("cache"), Self::AmbiguousRoot) => {
                "pass a full root ID from `details.root_ids` as `--root` to `blindhunk cache`"
            }
            (Some("cache"), Self::StoreError) => {
                "run `blindhunk cache repair` if the message names a damaged cache database; otherwise fix the store path or file it names"
            }
            (Some("cache"), Self::StoreBusy) => {
                "retry the `blindhunk cache` command when the other blindhunk process using the store has finished"
            }
            (Some("data"), Self::InvalidArgument) => {
                "`blindhunk data purge --all` without `--yes` deletes nothing and lists the root IDs and aliases; `blindhunk data --help` lists the flags"
            }
            (Some("data"), Self::ConflictingArguments) => {
                "drop one of the conflicting options; see `blindhunk data --help`"
            }
            (Some("data"), Self::OutputExists) => {
                "choose a path that does not exist; `blindhunk data export` never overwrites files"
            }
            (Some("data"), Self::IoError) => {
                "check that the output directory exists and is writable, then rerun `blindhunk data export`"
            }
            (Some("data"), Self::AmbiguousRoot) => {
                "pass a full root ID from `details.root_ids` as `--root` to `blindhunk data`"
            }
            (Some("data"), Self::StoreError) => {
                "fix the store path or file named in the message, then rerun the `blindhunk data` command"
            }
            (Some("data"), Self::StoreBusy) => {
                "retry the `blindhunk data` command when the other blindhunk process using the store has finished"
            }
            _ => self.default_remedy(),
        }
    }

    fn default_remedy(self) -> &'static str {
        match self {
            Self::InvalidArgument => "`blindhunk demo --help` lists the accepted values and flags",
            Self::UnknownArgument => "run `blindhunk --help` for the available flags and commands",
            Self::ConflictingArguments => {
                "drop one of the conflicting options; see `blindhunk demo --help`"
            }
            Self::InvalidFixture => {
                "use a directory in the layout docs/fixture-format.md describes"
            }
            Self::InvalidReplay => {
                "pass a report written by `blindhunk demo --format json` (schema_version 1)"
            }
            Self::OutputExists => {
                "choose a path that does not exist; blindhunk never overwrites files"
            }
            Self::IoError => "check that the path exists and is writable",
            Self::InvalidRevision => {
                "check the spelling of the revision, then run `git fetch --no-prune --all --tags` if it is a remote revision"
            }
            Self::MissingMergeBase => {
                "compare two explicit revisions with `blindhunk snapshot --base <A> --head <B>`"
            }
            Self::ShallowHistory => {
                "check the spelling of the revision, then fetch the missing history with `git fetch --no-prune --unshallow`; a fetch brings no reflog entries (`<ref>@{<n>}`, `<ref>@{<date>}`): for one of those give the commit ID"
            }
            Self::UnknownTaskStart => "pick one of the IDs in `details.task_start_ids`",
            Self::AmbiguousRoot => "pass a full root ID from `details.root_ids`",
            Self::StoreError => "fix the store path or file named in the message, then rerun",
            Self::StoreBusy => {
                "retry when the other blindhunk process using the store has finished"
            }
            Self::GitFailed => {
                "fix the `git` failure named in the message; if it names none, check that `git --version` reports 2.44 or newer; then rerun, and see `blindhunk snapshot --help`"
            }
            Self::TierNotApplicable => {
                "add `--runtime python` or `--runtime typescript`, or drop `--tier` to run the native demo"
            }
        }
    }
}

#[derive(Debug)]
pub struct CliError {
    pub code: ErrorCode,
    pub message: String,
    pub details: Option<Value>,
    /// The subcommand that failed (`snapshot`), `None` for the demo and for errors before one is known.
    pub command: Option<&'static str>,
    /// A remedy that fits this failure's cause; `None` takes the one of the command and code.
    pub remedy: Option<&'static str>,
}

impl CliError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
            command: None,
            remedy: None,
        }
    }

    pub fn in_command(mut self, command: &'static str) -> Self {
        self.command = Some(command);
        self
    }

    /// The one mapping of a root selector failure; `noun` words the message (`cache root`, `root`).
    pub fn from_root(e: RootError, noun: &str) -> Self {
        let cell = |s: &str| escape(s).replace('\n', "\\u{a}");
        let ids = |roots: &[blindhunk_repo::cache::maintenance::RootRef]| {
            roots.iter().map(|r| r.root_id.clone()).collect::<Vec<_>>()
        };
        match e {
            RootError::Store(e) => e.into(),
            RootError::NoRoot { selector, known } => Self {
                details: Some(json!({"root": selector, "root_ids": ids(&known)})),
                ..Self::new(
                    ErrorCode::InvalidArgument,
                    format!("no {noun} matches `{}`", cell(&selector)),
                )
            },
            RootError::Ambiguous { selector, roots } => Self {
                details: Some(json!({
                    "root": selector,
                    "root_ids": ids(&roots),
                    "paths": roots.iter().map(|r| r.root_path.clone()).collect::<Vec<_>>(),
                })),
                ..Self::new(
                    ErrorCode::AmbiguousRoot,
                    format!(
                        "the alias `{}` names {} roots; pass a full root ID",
                        cell(&selector),
                        roots.len()
                    ),
                )
            },
        }
    }

    pub fn from_clap(e: &clap::Error) -> Self {
        let code = match e.kind() {
            ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand => ErrorCode::UnknownArgument,
            ErrorKind::ArgumentConflict => ErrorCode::ConflictingArguments,
            _ => ErrorCode::InvalidArgument,
        };
        let rendered = e.render().to_string();
        // The first paragraph: a missing argument is named on the lines below the first.
        let first: Vec<&str> = rendered
            .lines()
            .take_while(|l| !l.is_empty())
            .map(str::trim)
            .collect();
        let first = first.join(" ");
        let message = match e.kind() {
            ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
                "a subcommand is required"
            }
            ErrorKind::MissingRequiredArgument => &first,
            _ => rendered.lines().next().unwrap_or_default(),
        };
        let message = message.strip_prefix("error: ").unwrap_or(message);
        let accepted = e.get(ContextKind::ValidValue).map(ToString::to_string);
        let message = match accepted.filter(|a| !a.is_empty()) {
            Some(accepted) if e.kind() == ErrorKind::InvalidValue => {
                format!("{message}; accepted: {accepted}")
            }
            _ => message.to_owned(),
        };
        let details: Map<String, Value> = [
            ("argument", ContextKind::InvalidArg),
            ("value", ContextKind::InvalidValue),
        ]
        .into_iter()
        .filter_map(|(k, kind)| Some((k, e.get(kind)?.to_string())))
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (k.to_owned(), Value::from(v)))
        .collect();
        Self {
            code,
            message,
            details: (!details.is_empty()).then_some(Value::Object(details)),
            command: None,
            remedy: None,
        }
    }

    /// One JSON object, or one plain line plus the remedy.
    pub fn print(&self, json: bool, err: &mut dyn Write) {
        let mut remedy = self
            .remedy
            .unwrap_or_else(|| self.code.remedy(self.command))
            .to_owned();
        if self.command == Some("prepare") {
            remedy = crate::prepare::as_called(&remedy);
        }
        let _ = if json {
            let body = json!({"error": {
                "code": self.code.as_str(),
                "message": self.message,
                "exit_code": self.code.exit_code(),
                "remedy": remedy,
                "retryable": self.code.retryable(),
                "details": self.details,
            }});
            writeln!(err, "{body}")
        } else {
            writeln!(
                err,
                "error: {}{}\nremedy: {remedy}",
                crate::render::cell(&self.message),
                self.candidates(&remedy)
            )
        };
    }

    /// The `details` lists the remedy points at, one candidate a line: text errors show no `details`.
    fn candidates(&self, remedy: &str) -> String {
        let mut out = String::new();
        let Some(details) = &self.details else {
            return out;
        };
        for key in ["root_ids", "task_start_ids"] {
            let named = remedy.contains(&format!("details.{key}"));
            let Some(ids) = details[key].as_array().filter(|_| named) else {
                continue;
            };
            let none = if ids.is_empty() { " none" } else { "" };
            let _ = write!(out, "\ndetails.{key}:{none}");
            for (i, id) in ids.iter().enumerate() {
                let id = crate::render::cell(id.as_str().unwrap_or_default());
                let _ = write!(out, "\n  {id}");
                if let Some(path) = details["paths"][i].as_str() {
                    let _ = write!(out, " {}", crate::render::cell(path));
                }
            }
        }
        out
    }
}

impl From<FixtureError> for CliError {
    fn from(e: FixtureError) -> Self {
        let code = match e.kind {
            FixtureErrorKind::UnknownVariant => ErrorCode::InvalidArgument,
            FixtureErrorKind::Invalid => ErrorCode::InvalidFixture,
        };
        Self::new(code, e.message)
    }
}

/// Clap reports before the format is parsed, so JSON mode comes from the raw arguments.
pub fn wants_json(argv: &[OsString]) -> bool {
    argv.iter().enumerate().any(|(i, a)| {
        a == "--json"
            || a == "--format=json"
            || (a == "--format" && argv.get(i + 1).is_some_and(|v| v == "json"))
    })
}

#[derive(Parser, Debug)]
#[command(name = "blindhunk", version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run the green-PR retry demonstration
    Demo(DemoArgs),
    /// Print the snapshot record of a directory
    Snapshot(SnapshotArgs),
    /// Inspect, prune and repair the disposable result cache
    Cache(CacheArgs),
    /// Export private run history or purge the user-private store
    Data(DataArgs),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum RuntimeArg {
    Native,
    Python,
    Typescript,
}

const TIER_HELP: &str = "\
Execution tier of the python and typescript runners (default: trusted-local)
  trusted-local: tests run on this host with your permissions; needs a provisioned pytest or vitest
  isolated: tests run in a container without network that shares the host kernel; needs Docker 29 or newer and `demo prepare --runtime <name> --apply`";

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum TierArg {
    TrustedLocal,
    Isolated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Format {
    Text,
    Json,
}

#[derive(Args, Debug)]
#[command(
    after_help = "exit 0 = demonstration matched; per-stage verdicts are data",
    args_conflicts_with_subcommands = true,
    disable_help_subcommand = true
)]
pub struct DemoArgs {
    #[command(subcommand)]
    pub command: Option<DemoCommand>,
    #[arg(long, value_enum, default_value = "native")]
    pub runtime: RuntimeArg,
    #[arg(long, value_enum, help = TIER_HELP)]
    pub tier: Option<TierArg>,
    /// Stage to report; repeatable (default: all)
    #[arg(long, value_enum)]
    pub stage: Vec<StageKind>,
    #[arg(long, default_value = "standard")]
    pub variant: String,
    /// Run the native fixture tree at PATH instead of the bundled one (native runtime only)
    #[arg(long, value_name = "PATH")]
    pub fixture_dir: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "text")]
    pub format: Format,
    /// Same as `--format json`
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
    /// Write the report to a new file at PATH instead of stdout; never overwrites
    #[arg(long, value_name = "PATH")]
    pub output: Option<PathBuf>,
    /// Re-render the stored JSON report at FILE without running anything
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["runtime", "tier", "stage", "variant", "fixture_dir"]
    )]
    pub replay: Option<PathBuf>,
    /// Disable colour (also honours NO_COLOR)
    #[arg(long)]
    pub no_color: bool,
    /// Accepted for compatibility; does not block the network at `trusted-local`
    #[arg(long)]
    pub offline: bool,
    /// Accepted for compatibility; the demo never prompts
    #[arg(long)]
    pub no_input: bool,
}

#[derive(Subcommand, Debug)]
pub enum DemoCommand {
    /// Preview or install the prepared dependencies of the isolated tier (unstable)
    #[command(hide = true)]
    Prepare(PrepareArgs),
}

#[derive(Args, Debug)]
pub struct PrepareArgs {
    #[arg(long, value_enum)]
    pub runtime: prepare::Runtime,
    /// Download and install; without it only the plan is printed
    #[arg(long)]
    pub apply: bool,
    /// Allow no network: only the preview is possible
    #[arg(long, conflicts_with = "apply")]
    pub offline: bool,
}

const SNAPSHOT_AFTER_HELP: &str = "\
Exit codes:
  0  snapshot printed
  2  inconclusive: store_busy, the only retryable error; or no git 2.44 or newer, and a
     directory snapshot with comparison unavailable is printed
  3  invalid invocation or refusal; stderr carries the error code and its remedy. Without git
     2.44 or newer, revision and task start selections (--base, --head, --merge-base, --commit,
     --capture-task-start, --task-start) exit 3 git_failed

Error codes:
  invalid_argument (exit 3)
  unknown_argument (exit 3)
  conflicting_arguments (exit 3)
  io_error (exit 3)
  invalid_revision (exit 3)
  missing_merge_base (exit 3)
  shallow_history (exit 3)
  unknown_task_start (exit 3)
  ambiguous_root (exit 3)
  store_error (exit 3)
  store_busy (exit 2)
  git_failed (exit 3)";

#[derive(Args, Debug)]
#[command(after_help = SNAPSHOT_AFTER_HELP)]
pub struct SnapshotArgs {
    /// Directory to snapshot (default: the current directory)
    #[arg(value_name = "PATH")]
    pub path: Option<PathBuf>,
    /// Compare the index against HEAD instead of the worktree
    #[arg(long)]
    pub staged: bool,
    /// Compare against this revision instead of HEAD
    #[arg(long, value_name = "REV")]
    pub base: Option<String>,
    /// Compare with this revision instead of the worktree (needs --base)
    #[arg(long, value_name = "REV")]
    pub head: Option<String>,
    /// Use the merge base of --base and the head (or HEAD) as the base
    #[arg(long)]
    pub merge_base: bool,
    /// Compare this commit with its first parent
    #[arg(long, value_name = "REV")]
    pub commit: Option<String>,
    /// Keep only entries at or below PATH (relative, repeatable)
    #[arg(long, value_name = "PATH")]
    pub paths: Vec<String>,
    /// List untracked files that are not ignored as added
    #[arg(long)]
    pub include_untracked: bool,
    /// Record the worktree as a task start and print its ID
    #[arg(long)]
    pub capture_task_start: bool,
    /// Report only changes since the captured task start ID
    #[arg(long, value_name = "ID")]
    pub task_start: Option<String>,
    #[arg(long, value_enum, default_value = "text")]
    pub format: Format,
    /// Same as `--format json`
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
    /// Accepted for compatibility; snapshot output is never coloured
    #[arg(long)]
    pub no_color: bool,
}

const CACHE_AFTER_HELP: &str = "\
Exit codes:
  0  done, or a prune preview (nothing deleted without --yes)
  2  inconclusive: store_busy, the only retryable error
  3  invalid invocation or refusal; stderr carries the error code and its remedy

Error codes:
  invalid_argument (exit 3)
  unknown_argument (exit 3)
  conflicting_arguments (exit 3)
  io_error (exit 3)
  ambiguous_root (exit 3)
  store_error (exit 3)
  store_busy (exit 2)

The cache is disposable; run history is never read or changed by these commands.";

#[derive(Args, Debug)]
#[command(after_help = CACHE_AFTER_HELP)]
pub struct CacheArgs {
    #[command(subcommand)]
    pub command: CacheCommand,
}

#[derive(Subcommand, Debug)]
pub enum CacheCommand {
    /// Entry count, bytes and age per root, plus the data and cache directories
    Stats(CacheOpts),
    /// Evict old or surplus entries; previews unless --yes is given
    Prune(PruneArgs),
    /// Quarantine corrupt entries and recreate an unreadable cache database
    Repair(CacheOpts),
}

#[derive(Args, Debug)]
pub struct CacheOpts {
    /// Limit the command to one root, by root ID or unique alias
    #[arg(long, value_name = "ID|ALIAS")]
    pub root: Option<String>,
    #[arg(long, value_enum, default_value = "text")]
    pub format: Format,
    /// Same as `--format json`
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
    /// Accepted for compatibility; cache output is never coloured
    #[arg(long)]
    pub no_color: bool,
}

#[derive(Args, Debug)]
pub struct PruneArgs {
    #[command(flatten)]
    pub opts: CacheOpts,
    /// Remove entries unused for more than N days
    #[arg(long, value_name = "N", default_value_t = 30)]
    pub retain_days: u64,
    /// After the age cut, remove the oldest entries until at most N bytes remain
    #[arg(long, value_name = "N")]
    pub max_bytes: Option<u64>,
    /// Delete the listed entries (without it nothing is deleted)
    #[arg(long)]
    pub yes: bool,
}

const DATA_AFTER_HELP: &str = "\
Exit codes:
  0  done, or a purge preview (nothing deleted without --yes)
  2  inconclusive: store_busy, the only retryable error
  3  invalid invocation or refusal; stderr carries the error code and its remedy

Error codes:
  invalid_argument (exit 3)
  unknown_argument (exit 3)
  conflicting_arguments (exit 3)
  output_exists (exit 3)
  io_error (exit 3)
  ambiguous_root (exit 3)
  store_error (exit 3)
  store_busy (exit 2)

Export never overwrites and writes no secrets, store key or cache payloads. Purge is irreversible:
export first.";

#[derive(Args, Debug)]
#[command(after_help = DATA_AFTER_HELP)]
pub struct DataArgs {
    #[command(subcommand)]
    pub command: DataCommand,
}

#[derive(Subcommand, Debug)]
pub enum DataCommand {
    /// Write a sanitized JSON archive (export.v1) of run history to a new file
    Export(ExportArgs),
    /// Remove one root or the whole store; previews unless --yes is given
    Purge(PurgeArgs),
}

#[derive(Args, Debug)]
pub struct ExportArgs {
    #[command(flatten)]
    pub opts: CacheOpts,
    /// New file for the archive; an existing path is refused, never overwritten
    #[arg(long, value_name = "PATH")]
    pub output: PathBuf,
}

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("scope").required(true).args(["root", "all"])))]
pub struct PurgeArgs {
    #[command(flatten)]
    pub opts: CacheOpts,
    /// Purge every root and remove the store
    #[arg(long)]
    pub all: bool,
    /// Delete (without it nothing is deleted)
    #[arg(long)]
    pub yes: bool,
}

impl DataArgs {
    pub fn opts(&self) -> &CacheOpts {
        match &self.command {
            DataCommand::Export(e) => &e.opts,
            DataCommand::Purge(p) => &p.opts,
        }
    }

    pub fn format(&self) -> Format {
        self.opts().format()
    }
}

impl CacheArgs {
    pub fn opts(&self) -> &CacheOpts {
        match &self.command {
            CacheCommand::Stats(o) | CacheCommand::Repair(o) => o,
            CacheCommand::Prune(p) => &p.opts,
        }
    }

    pub fn format(&self) -> Format {
        self.opts().format()
    }
}

impl CacheOpts {
    pub fn format(&self) -> Format {
        if self.json { Format::Json } else { self.format }
    }
}

impl SnapshotArgs {
    pub fn format(&self) -> Format {
        if self.json { Format::Json } else { self.format }
    }
}

impl DemoArgs {
    pub fn format(&self) -> Format {
        if self.json { Format::Json } else { self.format }
    }

    pub fn options(&self) -> Options {
        let runtime = match self.runtime {
            RuntimeArg::Native => RuntimeKind::NativeBuiltin,
            RuntimeArg::Python => RuntimeKind::PythonPytest,
            RuntimeArg::Typescript => RuntimeKind::TypescriptVitest,
        };
        let stages = if self.stage.is_empty() {
            StageKind::ALL.to_vec()
        } else {
            self.stage.clone()
        };
        Options {
            runtime,
            stages,
            variant: self.variant.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ErrorCode::*;

    #[test]
    fn remedies_name_their_own_command() {
        for (command, code, text) in [
            ("snapshot", StoreError, "rerun `blindhunk snapshot`"),
            (
                "snapshot",
                StoreBusy,
                "retry the `blindhunk snapshot` command",
            ),
            ("snapshot", UnknownTaskStart, "rerun `blindhunk snapshot`"),
            ("cache", AmbiguousRoot, "to `blindhunk cache`"),
            ("cache", StoreBusy, "retry the `blindhunk cache` command"),
            ("data", AmbiguousRoot, "to `blindhunk data`"),
            ("data", StoreError, "rerun the `blindhunk data` command"),
            ("data", InvalidArgument, "`blindhunk data purge --all`"),
            (
                "prepare",
                IoError,
                "restore the file named in the message or rebuild blindhunk from your checkout, then run `blindhunk demo prepare --runtime python|typescript --apply`",
            ),
        ] {
            let remedy = code.remedy(Some(command));
            assert!(remedy.contains(text), "{command} {code:?}: {remedy}");
        }
        // The demo and an unknown command keep the generic wording.
        assert_eq!(
            StoreError.remedy(None),
            "fix the store path or file named in the message, then rerun"
        );
        assert_eq!(
            AmbiguousRoot.remedy(None),
            "pass a full root ID from `details.root_ids`"
        );
    }
}
