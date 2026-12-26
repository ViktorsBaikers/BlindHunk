use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;

use blindhunk_core::report::RuntimeKind;
use blindhunk_graph::model::{DEPTH_DEFAULT, DEPTH_MAX, HEURISTIC_V1, LIMIT_DEFAULT, LIMIT_MAX};
use blindhunk_repo::store::RootError;
use clap::error::{ContextKind, ErrorKind};
use clap::{ArgAction, ArgGroup, Args, CommandFactory, Parser, Subcommand, ValueEnum};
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
    AdapterUnsupported,
    ConfigInvalid,
    ConfigForbidden,
    ConfigRelaxationRefused,
    ConcurrentEdit,
    RecoveryPending,
    RollbackUnavailable,
    UserModified,
    UnsafePath,
    SymbolNotFound,
    SymbolAmbiguous,
    InvalidCursor,
    TierForbidsExecution,
    EmbeddingUnavailable,
}

impl ErrorCode {
    pub const ALL: [Self; 30] = [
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
        Self::AdapterUnsupported,
        Self::ConfigInvalid,
        Self::ConfigForbidden,
        Self::ConfigRelaxationRefused,
        Self::ConcurrentEdit,
        Self::RecoveryPending,
        Self::RollbackUnavailable,
        Self::UserModified,
        Self::UnsafePath,
        Self::SymbolNotFound,
        Self::SymbolAmbiguous,
        Self::InvalidCursor,
        Self::TierForbidsExecution,
        Self::EmbeddingUnavailable,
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
            Self::AdapterUnsupported => "adapter_unsupported",
            Self::ConfigInvalid => "config_invalid",
            Self::ConfigForbidden => "config_forbidden",
            Self::ConfigRelaxationRefused => "config_relaxation_refused",
            Self::ConcurrentEdit => "concurrent_edit",
            Self::RecoveryPending => "recovery_pending",
            Self::RollbackUnavailable => "rollback_unavailable",
            Self::UserModified => "user_modified",
            Self::UnsafePath => "unsafe_path",
            Self::SymbolNotFound => "symbol_not_found",
            Self::SymbolAmbiguous => "symbol_ambiguous",
            Self::InvalidCursor => "invalid_cursor",
            Self::TierForbidsExecution => "tier_forbids_execution",
            Self::EmbeddingUnavailable => "embedding_unavailable",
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
    /// `flags` are the `--host` and `--scope` flags of the failing run.
    fn remedy(self, command: Option<&str>, flags: &str) -> String {
        let run = quoted_command(command, flags);
        let own = match (command, self) {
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
            (Some("impact"), Self::InvalidArgument | Self::UnknownArgument) => {
                "`blindhunk impact --help` lists the accepted values and flags"
            }
            (Some("impact"), Self::ConflictingArguments) => {
                "drop one of the conflicting options; see `blindhunk impact --help`"
            }
            (Some("impact"), Self::IoError) => {
                "check that the path exists and is readable, then rerun `blindhunk impact`"
            }
            (Some("impact"), Self::InvalidRevision) => {
                "check the spelling of the revision, then run `git fetch --no-prune --all --tags` if it is a remote revision, then rerun `blindhunk impact`"
            }
            (Some("impact"), Self::MissingMergeBase) => {
                "compare two explicit revisions with `blindhunk impact --base <A> --head <B>`"
            }
            (Some("impact"), Self::ShallowHistory) => {
                "check the spelling of the revision, then fetch the missing history with `git fetch --no-prune --unshallow`; a fetch brings no reflog entries (`<ref>@{<n>}`, `<ref>@{<date>}`): for one of those give the commit ID, then rerun `blindhunk impact`"
            }
            (Some("impact"), Self::StoreError) => {
                "fix the store path or file named in the message, then rerun `blindhunk impact`"
            }
            (Some("impact"), Self::StoreBusy) => {
                "retry `blindhunk impact` when the other blindhunk process using the store has finished"
            }
            (Some("impact"), Self::GitFailed) => {
                "fix the `git` failure named in the message; if it names none, check that `git --version` reports 2.44 or newer; then rerun `blindhunk impact`, and see `blindhunk impact --help`"
            }
            (Some(c), _) if is_setup(c) => return self.setup_remedy(c, &run),
            _ => return self.default_remedy(&run),
        };
        own.to_owned()
    }

    /// The arms of `doctor`, `init`, `install` and `config` (DEC-027); `run` is the quoted command.
    fn setup_remedy(self, command: &str, run: &str) -> String {
        match self {
            Self::InvalidArgument => {
                format!("`blindhunk {command} --help` lists the accepted values and flags")
            }
            Self::ConflictingArguments => {
                format!("drop one of the conflicting options; see `blindhunk {command} --help`")
            }
            Self::IoError => format!(
                "check that the path named in the message exists and that you can read it, and write it if {run} changes it, then rerun {run}"
            ),
            Self::GitFailed => {
                format!("fix the git problem named in the message, then rerun {run}")
            }
            Self::StoreError => {
                format!("fix the store path or file named in the message, then rerun {run}")
            }
            Self::StoreBusy => {
                format!("retry {run} when the other blindhunk process using the store has finished")
            }
            Self::OutputExists => format!(
                "edit the file named in the message or move it aside, then rerun {run}; blindhunk never overwrites files"
            ),
            _ => self.default_remedy(run),
        }
    }

    fn default_remedy(self, run: &str) -> String {
        let text = match self {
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
            Self::AdapterUnsupported => {
                return format!(
                    "drop the hosts listed in `details.unsupported` (each names its owner workspace), then rerun {run}"
                );
            }
            Self::ConfigInvalid => {
                return format!("fix the key named in the message, then rerun {run}");
            }
            Self::ConfigForbidden => {
                return format!(
                    "remove the forbidden `ai.*` or `core.telemetry` value named in the message, then rerun {run}"
                );
            }
            Self::ConfigRelaxationRefused => {
                return format!(
                    "edit the offending layer named in the message so it only tightens the bounding layer, then rerun {run}"
                );
            }
            Self::ConcurrentEdit => {
                return format!("a target changed during {run}; rerun it to plan again");
            }
            Self::RecoveryPending => return pending_remedy("", None, run, false),
            Self::RollbackUnavailable => {
                return format!(
                    "nothing to roll back: the latest change was a rollback or an uninstall; run `blindhunk install` or `blindhunk install update` first, then {run}"
                );
            }
            Self::UserModified => {
                return format!(
                    "the files in `details.files` were kept unchanged and every other file was processed; restore each kept block to its installed text or delete the whole block with both marker lines, then rerun {run}"
                );
            }
            Self::UnsafePath => {
                return format!(
                    "replace the path named in the message (a symlink, a hard link or a file with an ACL) with a plain regular file inside the scope root, then rerun {run}"
                );
            }
            Self::SymbolNotFound => {
                return format!(
                    "no symbol matched; pick a name from `details.nearest`, then rerun {run}"
                );
            }
            Self::SymbolAmbiguous => {
                return format!(
                    "several symbols matched; pass one ID from `details.matches` as `--symbol`, then rerun {run}"
                );
            }
            Self::InvalidCursor => {
                return format!(
                    "the snapshot changed since this cursor was issued; rerun {run} without `--cursor`"
                );
            }
            Self::TierForbidsExecution => {
                return format!(
                    "`--observe` runs project tests and needs an execution tier; rerun {run} with `--tier trusted-local` or `--tier isolated`"
                );
            }
            Self::EmbeddingUnavailable => {
                return format!(
                    "the model file named in the message is missing; fix `model` in the user `embedding.toml` or remove that file to disable embedding, then rerun {run}"
                );
            }
        };
        text.to_owned()
    }
}

/// The failing command as a remedy names it.
fn quoted_command(command: Option<&str>, flags: &str) -> String {
    command.map_or_else(
        || "the failing blindhunk command".to_owned(),
        |c| format!("`blindhunk {c}{flags}`"),
    )
}

/// How to repair a pending transaction; `flag` is the `--scope` flag of the repair, or empty,
/// and `root` the directory that it has to run in, when a `repair` here opens another journal.
fn pending_remedy(flag: &str, root: Option<&str>, run: &str, unsure: bool) -> String {
    let is = if unsure { "may be" } else { "is" };
    let root = root.map(|root| crate::render::cell(&crate::render::shell_word(root)));
    // In a subshell, so that the rerun is where the refused command was.
    let repair = |yes: &str| match &root {
        Some(root) => format!("(cd {root} && blindhunk install repair{flag}{yes})"),
        None => format!("blindhunk install repair{flag}{yes}"),
    };
    let (preview, apply) = (repair(""), repair(" --yes"));
    let doctor = if root.is_some() {
        ""
    } else {
        " (or `blindhunk doctor --fix --yes`)"
    };
    format!(
        "an interrupted install {is} pending (`details.txn_id`, `details.paths`); `{preview}` previews returning every file to the last committed state and `{apply}` applies it{doctor}, then rerun {run}"
    )
}

/// Whether `command` (`install update`) is one of the setup commands.
fn is_setup(command: &str) -> bool {
    matches!(
        command.split(' ').next(),
        Some("doctor" | "init" | "install" | "config")
    )
}

#[derive(Debug)]
pub struct CliError {
    pub code: ErrorCode,
    pub message: String,
    pub details: Option<Box<Value>>,
    /// The subcommand that failed (`snapshot`), `None` for the demo and for errors before one is known.
    pub command: Option<&'static str>,
    /// A remedy that fits this failure's cause; `None` takes the one of the command and code.
    /// `{run}` stands for the failing command with its flags, `{flags}` for the flags alone,
    /// `{paths_effect}` for what `--paths` does in that command.
    pub remedy: Option<&'static str>,
    /// The `--host`, `--scope` and `--policy` flags of the failing run, printable; `None` until
    /// one is set.
    /// Boxed: a `String` here would make every `Result` of this error too large.
    pub flags: Option<Box<String>>,
    /// Set while a transaction is pending, to the `--scope` flag of its repair (empty for the
    /// project scope): the remedy is then that repair, whatever the code.
    pub pending: Option<&'static str>,
    /// The transaction of `pending` may have been committed all the same.
    pub unsure: bool,
}

impl CliError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
            command: None,
            remedy: None,
            flags: None,
            pending: None,
            unsure: false,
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
                details: Some(Box::new(json!({"root": selector, "root_ids": ids(&known)}))),
                ..Self::new(
                    ErrorCode::InvalidArgument,
                    format!("no {noun} matches `{}`", cell(&selector)),
                )
            },
            RootError::Ambiguous { selector, roots } => Self {
                details: Some(Box::new(json!({
                    "root": selector,
                    "root_ids": ids(&roots),
                    "paths": roots.iter().map(|r| r.root_path.clone()).collect::<Vec<_>>(),
                }))),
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
            details: (!details.is_empty()).then(|| Box::new(Value::Object(details))),
            command: None,
            remedy: None,
            flags: None,
            pending: None,
            unsure: false,
        }
    }

    /// The remedy as it is printed, naming the command of this run.
    pub(crate) fn resolved_remedy(&self) -> String {
        let flags = self.flags.as_ref().map_or("", |f| f.as_str());
        let run = quoted_command(self.command, flags);
        let mut remedy = match (self.pending, self.remedy) {
            (Some(flag), _) => {
                let root = self.details.as_ref().and_then(|d| d["root"].as_str());
                pending_remedy(flag, root, &run, self.unsure)
            }
            (None, Some(remedy)) => {
                let command = self.command.unwrap_or("snapshot");
                let paths_effect = match command {
                    "impact" => "selects the symbols in it as targets",
                    _ => "limits the result to it",
                };
                let mut text = remedy
                    .replace("{run}", &run)
                    .replace("{command}", command)
                    .replace("{paths_effect}", paths_effect)
                    .replace("{flags}", flags);
                // A directory to run a command in, as `details.root` has it.
                if let Some(root) = self.details.as_ref().and_then(|d| d["root"].as_str()) {
                    let root = crate::render::cell(&crate::render::shell_word(root));
                    text = text.replace("{root}", &root);
                }
                text
            }
            (None, None) => self.code.remedy(self.command, flags),
        };
        if self.command == Some("prepare") {
            remedy = crate::prepare::as_called(&remedy);
        }
        // Of `doctor` the flags are its `--policy` alone, which not every text holds a place for.
        if self.command == Some("doctor") && !flags.is_empty() {
            crate::setup::doctor::name_policy(&mut remedy, flags);
        }
        remedy
    }

    /// One JSON object, or one plain line plus the remedy.
    pub fn print(&self, json: bool, err: &mut dyn Write) {
        let remedy = self.resolved_remedy();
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

    /// The `details` values the remedy points at, one candidate a line: text errors show no
    /// `details`.
    fn candidates(&self, remedy: &str) -> String {
        let mut out = String::new();
        let Some(details) = &self.details else {
            return out;
        };
        let cell = |v: &Value| crate::render::cell(v.as_str().unwrap_or(&v.to_string()));
        // An object (`{id, owner}`) shows its values on one line.
        let shown = |v: &Value| match v {
            Value::Object(o) => o.values().map(cell).collect::<Vec<_>>().join(" "),
            v => cell(v),
        };
        for key in [
            "root_ids",
            "task_start_ids",
            "unsupported",
            "txn_id",
            "paths",
            "files",
            "matches",
            "nearest",
        ] {
            if !remedy.contains(&format!("details.{key}")) {
                continue;
            }
            match &details[key] {
                Value::Null => {}
                Value::Array(items) => {
                    let none = if items.is_empty() { " none" } else { "" };
                    let _ = write!(out, "\ndetails.{key}:{none}");
                    for (i, item) in items.iter().enumerate() {
                        let _ = write!(out, "\n  {}", shown(item));
                        // `paths` runs beside an ID list: the path of each root.
                        if key.ends_with("_ids")
                            && let Some(path) = details["paths"][i].as_str()
                        {
                            let _ = write!(out, " {}", crate::render::cell(path));
                        }
                    }
                }
                one => {
                    let _ = write!(out, "\ndetails.{key}: {}", shown(one));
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
#[command(
    name = "blindhunk",
    version,
    after_help = "Setup order: doctor → init → config approve → install"
)]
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
    /// Show what a change affects: callers, context, missed changes, reuse and tests
    Impact(ImpactArgs),
    /// Inspect, prune and repair the disposable result cache
    Cache(CacheArgs),
    /// Export private run history or purge the user-private store
    Data(DataArgs),
    /// Report whether this repository and machine are ready, and preview fixes
    Doctor(DoctorArgs),
    /// Propose .blindhunk.toml for a repository without one; with --yes write and approve it
    Init(InitArgs),
    /// Install, update, roll back, repair or uninstall the managed adapter blocks
    Install(InstallArgs),
    /// Explain the effective configuration or approve the repository's
    Config(ConfigArgs),
}

/// The global flags of the setup command `name`, as clap declares them: each `--long` spelling with
/// its action.
fn global_flags(name: &str) -> Vec<(String, ArgAction)> {
    Cli::command()
        .find_subcommand(name)
        .into_iter()
        .flat_map(clap::Command::get_arguments)
        .filter(|arg| arg.is_global_set())
        .filter_map(|arg| Some((format!("--{}", arg.get_long()?), arg.get_action().clone())))
        .collect()
}

/// Where the subcommand of `argv[1]` stands, by the names clap declares. A word after a flag that
/// takes a value is that value, and no word past `--` is a subcommand.
pub(crate) fn action_at(argv: &[OsString]) -> Option<usize> {
    let name = argv.get(1)?.to_str()?;
    let (cli, flags) = (Cli::command(), global_flags(name));
    let actions: Vec<&str> = cli
        .find_subcommand(name)?
        .get_subcommands()
        .map(clap::Command::get_name)
        .collect();
    let valued = |word: &OsString| {
        flags
            .iter()
            .any(|(flag, action)| action.takes_values() && word.as_os_str() == flag.as_str())
    };
    (2..argv.len())
        .take_while(|&i| argv[i] != "--")
        .find(|&i| actions.iter().any(|a| argv[i] == *a) && !valued(&argv[i - 1]))
}

impl Command {
    /// Clap lets a global flag after a subcommand silently replace the same flag before it, where
    /// it refuses the pair on one side. Such a line is refused, so no given choice is dropped.
    pub fn overridden_flag(&self, argv: &[OsString]) -> Option<CliError> {
        let command = match self {
            Self::Install(args) => args.command_name(),
            Self::Config(args) => args.command_name(),
            _ => return None,
        };
        let (name, _) = command.split_once(' ')?;
        let is = |word: &OsString, flag: &str| {
            let rest = word.as_encoded_bytes().strip_prefix(flag.as_bytes());
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(b"="))
        };
        let count = |words: &[OsString], flag: &str| words.iter().filter(|w| is(w, flag)).count();
        let (before, after) = argv.split_at(action_at(argv)?);
        // A list flag (`--host`) repeats on one side, so only both sides drop a list.
        let twice = global_flags(name)
            .into_iter()
            .find(|(flag, kind)| match kind {
                ArgAction::Append => count(before, flag) > 0 && count(after, flag) > 0,
                _ => count(argv, flag) > 1,
            })
            .map(|(flag, _)| flag);
        let message = match twice {
            Some(flag) => format!("the argument '{flag}' cannot be used multiple times"),
            None if count(argv, "--json") > 0 && count(argv, "--format") > 0 => {
                "the argument '--json' cannot be used with '--format <FORMAT>'".to_owned()
            }
            None => return None,
        };
        Some(CliError::new(ErrorCode::ConflictingArguments, message).in_command(command))
    }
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

const IMPACT_AFTER_HELP: &str = "\
Exit codes:
  0  record printed, also when it names files it could not analyse
  2  inconclusive: store_busy, the only retryable error
  3  invalid invocation or refusal; stderr carries the error code and its remedy
  130  an --observe or --compare run was cancelled

Error codes:
  invalid_argument (exit 3)
  unknown_argument (exit 3)
  conflicting_arguments (exit 3)
  io_error (exit 3)
  invalid_revision (exit 3)
  missing_merge_base (exit 3)
  shallow_history (exit 3)
  config_invalid (exit 3)
  config_forbidden (exit 3)
  config_relaxation_refused (exit 3)
  store_error (exit 3)
  store_busy (exit 2)
  git_failed (exit 3)
  symbol_not_found (exit 3)
  symbol_ambiguous (exit 3)
  invalid_cursor (exit 3)
  tier_forbids_execution (exit 3)
  embedding_unavailable (exit 3)";

/// `--query`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum QueryArg {
    Callers,
    Callees,
    Importers,
    Consumers,
    Context,
    Missed,
    Reuse,
    Tests,
    Graph,
}

/// `--tier` of `impact`: unlike the demo it may be `inspect`, which runs nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ImpactTierArg {
    Inspect,
    TrustedLocal,
    Isolated,
}

/// A count in `1..=MAX`.
fn up_to<const MAX: u32>(text: &str) -> Result<u32, String> {
    text.parse()
        .ok()
        .filter(|n| (1..=MAX).contains(n))
        .ok_or_else(|| format!("use a value in 1..={MAX}"))
}

#[derive(Args, Debug)]
#[command(after_help = IMPACT_AFTER_HELP)]
pub struct ImpactArgs {
    /// Directory to analyse (default: the current directory)
    #[arg(value_name = "PATH")]
    pub path: Option<PathBuf>,
    /// Analyse the index against HEAD instead of the worktree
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
    /// List untracked files that are not ignored as added
    #[arg(long)]
    pub include_untracked: bool,
    /// Ask about the symbols of files at or below P (repeatable); the whole root is analysed
    #[arg(long, value_name = "P")]
    pub paths: Vec<String>,
    /// Ask about this symbol, by name or ID
    #[arg(long, value_name = "NAME|BH-SYM-…")]
    pub symbol: Option<String>,
    /// What to ask; without it, the sections of the change
    #[arg(long, value_enum)]
    pub query: Option<QueryArg>,
    /// Hops to follow, at most 10
    #[arg(long, value_name = "N", default_value_t = DEPTH_DEFAULT, value_parser = up_to::<DEPTH_MAX>)]
    pub depth: u32,
    /// Items a page, at most 500
    #[arg(long, value_name = "N", default_value_t = LIMIT_DEFAULT, value_parser = up_to::<LIMIT_MAX>)]
    pub limit: u32,
    /// The next_cursor of the page before
    #[arg(long, value_name = "TOKEN")]
    pub cursor: Option<String>,
    /// Commits of history to read, at most 5000
    #[arg(
        long,
        value_name = "N",
        default_value_t = HEURISTIC_V1.history_default,
        value_parser = up_to::<{ HEURISTIC_V1.history_max }>
    )]
    pub history: u32,
    /// Run the selected tests and record the calls they make (needs --tier)
    #[arg(long)]
    pub observe: bool,
    /// Run reuse candidates against each other (needs --query reuse)
    #[arg(long)]
    pub compare: bool,
    /// Execution tier of --observe and --compare
    #[arg(long, value_enum, value_name = "TIER")]
    pub tier: Option<ImpactTierArg>,
    #[arg(long, value_enum, default_value = "text")]
    pub format: Format,
    /// Same as `--format json`
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
    /// Plain text without colour, as with a non-empty NO_COLOR
    #[arg(long)]
    pub no_color: bool,
}

impl ImpactArgs {
    pub fn format(&self) -> Format {
        if self.json { Format::Json } else { self.format }
    }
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
    ///
    /// The install journal goes too: remove the installed blocks first with `blindhunk install uninstall`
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

const DOCTOR_AFTER_HELP: &str = "\
Exit codes:
  0  report or fix preview printed; this is not readiness
  2  inconclusive: store_busy, the only retryable error
  3  invalid invocation or refusal; stderr carries the error code and its remedy
  --fix prepare-python|prepare-typescript --yes exits 0 (prepared), 2 (failed) or 130 (cancelled)

Error codes:
  invalid_argument (exit 3)
  unknown_argument (exit 3)
  conflicting_arguments (exit 3)
  io_error (exit 3)
  adapter_unsupported (exit 3)
  config_invalid (exit 3)
  concurrent_edit (exit 3)
  user_modified (exit 3)
  unsafe_path (exit 3)
  store_error (exit 3)
  store_busy (exit 2)
  git_failed (exit 3)";

const INIT_AFTER_HELP: &str = "\
Exit codes:
  0  proposal printed (nothing written without --yes), or written and approved
  2  inconclusive: store_busy, the only retryable error
  3  invalid invocation or refusal; stderr carries the error code and its remedy

Error codes:
  invalid_argument (exit 3)
  unknown_argument (exit 3)
  conflicting_arguments (exit 3)
  output_exists (exit 3)
  io_error (exit 3)
  config_invalid (exit 3)
  config_forbidden (exit 3)
  config_relaxation_refused (exit 3)
  unsafe_path (exit 3)
  store_error (exit 3)
  store_busy (exit 2)
  git_failed (exit 3)";

const INSTALL_AFTER_HELP: &str = "\
Exit codes:
  0  done, or a preview (nothing written without --yes)
  2  inconclusive: store_busy, the only retryable error
  3  invalid invocation or refusal; stderr carries the error code and its remedy

Error codes:
  invalid_argument (exit 3)
  unknown_argument (exit 3)
  conflicting_arguments (exit 3)
  io_error (exit 3)
  adapter_unsupported (exit 3)
  config_invalid (exit 3)
  config_forbidden (exit 3)
  config_relaxation_refused (exit 3)
  concurrent_edit (exit 3)
  recovery_pending (exit 3)
  rollback_unavailable (exit 3)
  user_modified (exit 3)
  unsafe_path (exit 3)
  store_error (exit 3)
  store_busy (exit 2)
  git_failed (exit 3)";

const CONFIG_AFTER_HELP: &str = "\
Exit codes:
  0  configuration explained or approved
  2  inconclusive: store_busy, the only retryable error
  3  invalid invocation or refusal; stderr carries the error code and its remedy

Error codes:
  invalid_argument (exit 3)
  unknown_argument (exit 3)
  conflicting_arguments (exit 3)
  io_error (exit 3)
  config_invalid (exit 3)
  config_forbidden (exit 3)
  config_relaxation_refused (exit 3)
  store_error (exit 3)
  store_busy (exit 2)
  git_failed (exit 3)";

/// The output flags of the setup commands, accepted before and after a subcommand.
#[derive(Args, Debug)]
pub struct OutputOpts {
    #[arg(long, value_enum, default_value = "text", global = true)]
    pub format: Format,
    /// Same as `--format json`
    #[arg(long, conflicts_with = "format", global = true)]
    pub json: bool,
    /// Accepted for compatibility; setup output is never coloured
    #[arg(long, global = true)]
    pub no_color: bool,
}

impl OutputOpts {
    pub fn format(&self) -> Format {
        if self.json { Format::Json } else { self.format }
    }
}

#[derive(Args, Debug)]
#[command(after_help = DOCTOR_AFTER_HELP)]
pub struct DoctorArgs {
    /// Preview the safe local fixes, or only the fix ID (`prepare-python`, `prepare-typescript` or one that `--fix` lists)
    #[arg(long, value_name = "ID", num_args = 0..=1)]
    pub fix: Option<Option<String>>,
    /// Apply what --fix previews
    #[arg(long)]
    pub yes: bool,
    /// Trusted policy file that bounds the configuration
    #[arg(long, value_name = "PATH")]
    pub policy: Option<PathBuf>,
    #[command(flatten)]
    pub output: OutputOpts,
}

impl DoctorArgs {
    pub fn format(&self) -> Format {
        self.output.format()
    }
}

#[derive(Args, Debug)]
#[command(after_help = INIT_AFTER_HELP)]
pub struct InitArgs {
    /// Print the proposal and write nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Write the proposal and approve it (without it nothing is written)
    #[arg(long)]
    pub yes: bool,
    /// Trusted policy file that bounds the configuration
    #[arg(long, value_name = "PATH")]
    pub policy: Option<PathBuf>,
    #[command(flatten)]
    pub output: OutputOpts,
}

impl InitArgs {
    pub fn format(&self) -> Format {
        self.output.format()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ScopeArg {
    Project,
    User,
}

#[derive(Args, Debug)]
#[command(after_help = INSTALL_AFTER_HELP)]
pub struct InstallArgs {
    #[command(subcommand)]
    pub action: Option<InstallAction>,
    /// Comma-separated adapter IDs to act on
    #[arg(long, value_name = "LIST", value_delimiter = ',', global = true)]
    pub host: Vec<String>,
    /// Where to write: below the repository root, or below HOME
    #[arg(long, value_enum, default_value = "project", global = true)]
    pub scope: ScopeArg,
    /// Apply the plan (without it nothing is written)
    #[arg(long, global = true)]
    pub yes: bool,
    /// Trusted policy file that bounds the configuration
    #[arg(long, value_name = "PATH", global = true)]
    pub policy: Option<PathBuf>,
    #[command(flatten)]
    pub output: OutputOpts,
}

#[derive(Subcommand, Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallAction {
    /// Move the installed blocks to the current adapter version
    #[command(after_help = INSTALL_AFTER_HELP)]
    Update,
    /// Revert the newest install or update
    #[command(after_help = INSTALL_AFTER_HELP)]
    Rollback,
    /// Recover an interrupted install and re-create missing blocks
    #[command(after_help = INSTALL_AFTER_HELP)]
    Repair,
    /// Remove the managed blocks
    #[command(after_help = INSTALL_AFTER_HELP)]
    Uninstall,
}

impl InstallArgs {
    pub fn format(&self) -> Format {
        self.output.format()
    }

    /// The command as errors name it.
    pub fn command_name(&self) -> &'static str {
        match self.action {
            None => "install",
            Some(InstallAction::Update) => "install update",
            Some(InstallAction::Rollback) => "install rollback",
            Some(InstallAction::Repair) => "install repair",
            Some(InstallAction::Uninstall) => "install uninstall",
        }
    }
}

#[derive(Args, Debug)]
#[command(after_help = CONFIG_AFTER_HELP)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: ConfigAction,
    #[command(flatten)]
    pub output: OutputOpts,
}

#[derive(Subcommand, Debug)]
pub enum ConfigAction {
    /// List every effective key with its origin and the layer that bounds it
    #[command(after_help = CONFIG_AFTER_HELP)]
    Explain {
        /// Trusted policy file that bounds the configuration
        #[arg(long, value_name = "PATH")]
        policy: Option<PathBuf>,
    },
    /// Approve the current bytes of .blindhunk.toml
    #[command(after_help = CONFIG_AFTER_HELP)]
    Approve,
}

impl ConfigArgs {
    pub fn format(&self) -> Format {
        self.output.format()
    }

    /// The command as errors name it.
    pub fn command_name(&self) -> &'static str {
        match self.action {
            ConfigAction::Explain { .. } => "config explain",
            ConfigAction::Approve => "config approve",
        }
    }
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
    use super::CliError;
    use super::ErrorCode::{self, *};
    use serde_json::{Value, json};

    fn printed(error: &CliError, as_json: bool) -> String {
        let mut err = Vec::new();
        error.print(as_json, &mut err);
        String::from_utf8(err).unwrap()
    }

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
            let remedy = code.remedy(Some(command), "");
            assert!(remedy.contains(text), "{command} {code:?}: {remedy}");
        }
        // The demo and an unknown command keep the generic wording.
        assert_eq!(
            StoreError.remedy(None, ""),
            "fix the store path or file named in the message, then rerun"
        );
        assert_eq!(
            AmbiguousRoot.remedy(None, ""),
            "pass a full root ID from `details.root_ids`"
        );
    }

    #[test]
    fn impact_codes_exit_three_with_command_remedies() {
        let new = [
            (
                SymbolNotFound,
                "symbol_not_found",
                "no symbol matched; pick a name from `details.nearest`, then rerun `blindhunk <cmd>`",
            ),
            (
                SymbolAmbiguous,
                "symbol_ambiguous",
                "several symbols matched; pass one ID from `details.matches` as `--symbol`, then rerun `blindhunk <cmd>`",
            ),
            (
                InvalidCursor,
                "invalid_cursor",
                "the snapshot changed since this cursor was issued; rerun `blindhunk <cmd>` without `--cursor`",
            ),
            (
                TierForbidsExecution,
                "tier_forbids_execution",
                "`--observe` runs project tests and needs an execution tier; rerun `blindhunk <cmd>` with `--tier trusted-local` or `--tier isolated`",
            ),
            (
                EmbeddingUnavailable,
                "embedding_unavailable",
                "the model file named in the message is missing; fix `model` in the user `embedding.toml` or remove that file to disable embedding, then rerun `blindhunk <cmd>`",
            ),
        ];
        // What `impact` says of the codes it shares with other commands.
        let shared = [
            (
                InvalidArgument,
                "`blindhunk impact --help` lists the accepted values and flags",
            ),
            (
                UnknownArgument,
                "`blindhunk impact --help` lists the accepted values and flags",
            ),
            (
                ConflictingArguments,
                "drop one of the conflicting options; see `blindhunk impact --help`",
            ),
            (
                IoError,
                "check that the path exists and is readable, then rerun `blindhunk impact`",
            ),
            (
                InvalidRevision,
                "check the spelling of the revision, then run `git fetch --no-prune --all --tags` if it is a remote revision, then rerun `blindhunk impact`",
            ),
            (
                MissingMergeBase,
                "compare two explicit revisions with `blindhunk impact --base <A> --head <B>`",
            ),
            (
                ShallowHistory,
                "check the spelling of the revision, then fetch the missing history with `git fetch --no-prune --unshallow`; a fetch brings no reflog entries (`<ref>@{<n>}`, `<ref>@{<date>}`): for one of those give the commit ID, then rerun `blindhunk impact`",
            ),
            (
                ConfigInvalid,
                "fix the key named in the message, then rerun `blindhunk impact`",
            ),
            (
                StoreError,
                "fix the store path or file named in the message, then rerun `blindhunk impact`",
            ),
            (
                StoreBusy,
                "retry `blindhunk impact` when the other blindhunk process using the store has finished",
            ),
            (
                GitFailed,
                "fix the `git` failure named in the message; if it names none, check that `git --version` reports 2.44 or newer; then rerun `blindhunk impact`, and see `blindhunk impact --help`",
            ),
        ];
        for (code, name, remedy) in new {
            assert!(ErrorCode::ALL.contains(&code), "{name}");
            let error = CliError::new(code, "m").in_command("impact");
            let body: Value = serde_json::from_str(&printed(&error, true)).unwrap();
            assert_eq!(
                body["error"],
                json!({"code": name, "message": "m", "exit_code": 3, "retryable": false,
                    "details": null, "remedy": remedy.replace("<cmd>", "impact")}),
            );
        }
        for (code, remedy) in shared {
            let error = CliError::new(code, "m").in_command("impact");
            assert_eq!(error.resolved_remedy(), remedy, "{code:?}");
        }
    }

    #[test]
    fn setup_codes_exit_three_with_command_remedies() {
        let new = [
            (
                AdapterUnsupported,
                "adapter_unsupported",
                "drop the hosts listed in `details.unsupported` (each names its owner workspace), then rerun `blindhunk <cmd>`",
            ),
            (
                ConfigInvalid,
                "config_invalid",
                "fix the key named in the message, then rerun `blindhunk <cmd>`",
            ),
            (
                ConfigForbidden,
                "config_forbidden",
                "remove the forbidden `ai.*` or `core.telemetry` value named in the message, then rerun `blindhunk <cmd>`",
            ),
            (
                ConfigRelaxationRefused,
                "config_relaxation_refused",
                "edit the offending layer named in the message so it only tightens the bounding layer, then rerun `blindhunk <cmd>`",
            ),
            (
                ConcurrentEdit,
                "concurrent_edit",
                "a target changed during `blindhunk <cmd>`; rerun it to plan again",
            ),
            (
                RecoveryPending,
                "recovery_pending",
                "an interrupted install is pending (`details.txn_id`, `details.paths`); `blindhunk install repair` previews returning every file to the last committed state and `blindhunk install repair --yes` applies it (or `blindhunk doctor --fix --yes`), then rerun `blindhunk <cmd>`",
            ),
            (
                RollbackUnavailable,
                "rollback_unavailable",
                "nothing to roll back: the latest change was a rollback or an uninstall; run `blindhunk install` or `blindhunk install update` first, then `blindhunk <cmd>`",
            ),
            (
                UserModified,
                "user_modified",
                "the files in `details.files` were kept unchanged and every other file was processed; restore each kept block to its installed text or delete the whole block with both marker lines, then rerun `blindhunk <cmd>`",
            ),
            (
                UnsafePath,
                "unsafe_path",
                "replace the path named in the message (a symlink, a hard link or a file with an ACL) with a plain regular file inside the scope root, then rerun `blindhunk <cmd>`",
            ),
        ];
        let setup = [
            (
                InvalidArgument,
                "`blindhunk <cmd> --help` lists the accepted values and flags",
            ),
            (
                ConflictingArguments,
                "drop one of the conflicting options; see `blindhunk <cmd> --help`",
            ),
            (
                IoError,
                "check that the path named in the message exists and that you can read it, and write it if `blindhunk <cmd>` changes it, then rerun `blindhunk <cmd>`",
            ),
            (
                GitFailed,
                "fix the git problem named in the message, then rerun `blindhunk <cmd>`",
            ),
            (
                StoreError,
                "fix the store path or file named in the message, then rerun `blindhunk <cmd>`",
            ),
            (
                StoreBusy,
                "retry `blindhunk <cmd>` when the other blindhunk process using the store has finished",
            ),
            (
                OutputExists,
                "edit the file named in the message or move it aside, then rerun `blindhunk <cmd>`; blindhunk never overwrites files",
            ),
        ];
        let body = |error: CliError| -> Value {
            serde_json::from_str::<Value>(&printed(&error, true)).unwrap()["error"].take()
        };
        for command in [
            "doctor",
            "init",
            "install",
            "install update",
            "install rollback",
            "install repair",
            "install uninstall",
            "config",
            "config explain",
            "config approve",
        ] {
            for (code, name, remedy) in new {
                assert!(ErrorCode::ALL.contains(&code), "{name}");
                assert_eq!((code.exit_code(), code.retryable()), (3, false), "{name}");
                let e = body(CliError::new(code, "m").in_command(command));
                assert_eq!(
                    e,
                    json!({"code": name, "message": "m", "exit_code": 3, "retryable": false,
                        "details": null, "remedy": remedy.replace("<cmd>", command)}),
                );
            }
            for (code, remedy) in setup {
                let e = body(CliError::new(code, "m").in_command(command));
                assert_eq!(e["remedy"], remedy.replace("<cmd>", command), "{code:?}");
            }
        }
        assert_eq!((StoreBusy.exit_code(), StoreBusy.retryable()), (2, true));
        assert!(
            body(CliError::new(UserModified, "m").in_command("install uninstall"))["remedy"]
                .as_str()
                .unwrap()
                .ends_with("then rerun `blindhunk install uninstall`")
        );
        for (code, name, remedy) in new {
            assert_eq!(
                body(CliError::new(code, "m"))["remedy"],
                remedy.replace("`blindhunk <cmd>`", "the failing blindhunk command"),
                "{name}"
            );
        }

        let text = |code, details| {
            let mut error = CliError::new(code, "m").in_command("install");
            error.details = Some(Box::new(details));
            let printed = printed(&error, false);
            let (listed, _) = printed.split_once("\nremedy: ").unwrap();
            listed.to_owned()
        };
        assert_eq!(
            text(
                AdapterUnsupported,
                json!({"unsupported": [{"id": "codex", "owner": "blindhunk-hosts-codex"}]})
            ),
            "error: m\ndetails.unsupported:\n  codex blindhunk-hosts-codex"
        );
        assert_eq!(
            text(
                RecoveryPending,
                json!({"txn_id": "ab12", "paths": ["AGENTS.md", "a\nremedy: forged\u{1b}"]})
            ),
            "error: m\ndetails.txn_id: ab12\ndetails.paths:\n  AGENTS.md\n  a\\u{a}remedy: forged\\u{1b}"
        );
        assert_eq!(
            text(UserModified, json!({"files": ["AGENTS.md"]})),
            "error: m\ndetails.files:\n  AGENTS.md"
        );
    }
}
