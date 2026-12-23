#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod cache_cmd;
pub mod cli;
pub mod data_cmd;
pub mod demo;
pub mod expect;
pub mod fixture;
pub mod native;
pub mod prepare;
pub mod render;
pub mod replay;
pub mod runtime;
pub mod setup;
pub mod snapshot_cmd;

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use blindhunk_core::report::{CheckStatus, Report, State, TrustTier};
use blindhunk_repo::store::Location;
use blindhunk_runner::outcome::ISOLATED_NOTE;
use clap::Parser;

use cli::{
    Cli, CliError, Command, ConfigAction, DemoArgs, DemoCommand, EXIT_INVALID, ErrorCode, Format,
    PrepareArgs, RuntimeArg, TierArg,
};
use fixture::FixtureSource;
use render::write_report;

fn cancelled(skipped: usize, err: &mut dyn Write) {
    let _ = writeln!(err, "cancelled; {skipped} cells not run");
}

/// Removes `path` only while it still names the file this run created.
fn remove_created(path: &Path, file: &File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let same = |a: fs::Metadata, b: fs::Metadata| a.dev() == b.dev() && a.ino() == b.ino();
        if file
            .metadata()
            .and_then(|a| Ok(same(a, fs::symlink_metadata(path)?)))
            .unwrap_or(false)
        {
            let _ = fs::remove_file(path);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        let _ = fs::remove_file(path);
    }
}

fn io_error(path: &Path, e: &io::Error) -> CliError {
    let shown = path.display();
    if e.kind() == ErrorKind::AlreadyExists {
        CliError::new(
            ErrorCode::OutputExists,
            format!("output path `{shown}` already exists"),
        )
    } else {
        CliError::new(ErrorCode::IoError, format!("cannot write `{shown}`: {e}"))
    }
}

/// Creates `path` (never overwriting) and writes `body`; true when cancel removed it again.
fn write_new(path: &Path, body: &str) -> Result<bool, CliError> {
    if runtime::cancel_requested() {
        return Ok(true);
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| io_error(path, &e))?;
    let wrote = file.write_all(body.as_bytes()).and_then(|()| file.flush());
    let cancel = runtime::cancel_requested();
    if wrote.is_err() || cancel {
        remove_created(path, &file);
    }
    wrote.map_err(|e| io_error(path, &e))?;
    Ok(cancel)
}

pub struct Delivery<'a> {
    pub format: Format,
    pub color: bool,
    pub output: Option<&'a Path>,
}

/// Plain delivery to `out` (no colour, no file); invocation errors are printed to `err` as text.
pub fn emit(report: &Report, format: Format, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let plain = Delivery {
        format,
        color: false,
        output: None,
    };
    deliver(report, &plain, out, err).unwrap_or_else(|e| {
        e.print(false, err);
        e.code.exit_code()
    })
}

/// Delivers the report to `output` or `out`; a cancelled run prints nothing there and one line to `err`.
pub fn deliver(
    report: &Report,
    d: &Delivery,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, CliError> {
    let Delivery {
        format,
        color,
        output,
    } = *d;
    let replayed = report.replay.is_some();
    if !replayed && report.demo_verdict.state == State::Cancelled {
        let skipped = report
            .matrix
            .cells
            .iter()
            .filter(|c| c.status == CheckStatus::Cancelled)
            .count();
        cancelled(skipped, err);
        return Ok(report.process_exit_code);
    }
    if format == Format::Text {
        for line in refusal_lines(report) {
            let _ = writeln!(err, "{line}");
        }
    }
    let mut body = match (format, &report.replay) {
        (Format::Json, _) => render::json(report),
        (Format::Text, None) => render::text_with(report, color),
        (Format::Text, Some(r)) => replay::banner(r) + &render::text_with(report, color),
    };
    // A replay exits 0 whatever the stored run concluded.
    let code = if replayed {
        0
    } else {
        report.process_exit_code
    };
    if let Some(path) = output {
        // A file holds all of the text; on a terminal the refusals come on stderr.
        if format == Format::Text {
            for line in refusal_lines(report) {
                body.push_str(&line);
                body.push('\n');
            }
        }
        if write_new(path, &body)? {
            cancelled(0, err);
            return Ok(130);
        }
        return Ok(code);
    }
    write_report(out, &body, "report", code)
}

/// One `refused: <code>: <remedy>` line per distinct refusal, escaped like any report data.
fn refusal_lines(report: &Report) -> Vec<String> {
    let refusals = report.run.execution.iter().flat_map(|e| &e.refusals);
    let mut lines = Vec::new();
    for refusal in refusals {
        let code = serde_json::to_value(refusal.code)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        let remedy = prepare::as_called(&render::cell(&refusal.remedy));
        let line = format!("refused: {code}: {remedy}");
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines
}

fn source(args: &DemoArgs) -> Result<FixtureSource, CliError> {
    match &args.fixture_dir {
        None => Ok(FixtureSource::Embedded),
        Some(_) if args.runtime != RuntimeArg::Native => Err(CliError::new(
            ErrorCode::ConflictingArguments,
            "--fixture-dir is native-only: python and typescript run only the bundled controlled fixtures",
        )),
        Some(path) => Ok(FixtureSource::directory(path)?),
    }
}

/// Colour needs a terminal stdout (a file is never coloured), no `--no-color` and no non-empty `NO_COLOR`.
pub fn color_for(args: &DemoArgs, stdout_is_terminal: bool, no_color_env: Option<&OsStr>) -> bool {
    render::use_color(
        stdout_is_terminal && args.output.is_none(),
        args.no_color,
        no_color_env,
    )
}

/// The python or typescript demo at the isolated tier; a refusal stays one, at that tier.
fn run_isolated(args: &DemoArgs) -> Result<Report, CliError> {
    let opts = args.options();
    let source = source(args)?;
    let mut fixture = fixture::load(opts.runtime, &opts.variant, &source)?;
    // Following a finding's reproduce command must not lower the tier.
    let tier = ["--tier", "isolated"].map(String::from);
    fixture.reproduce_args.extend(tier);
    let expected = fixture::load_expected(opts.runtime, &source)?;
    #[cfg(unix)]
    let rt: Box<dyn runtime::Runtime> = {
        use runtime::{python::Python, typescript::Typescript};
        let cache = Location::from_env()?.cache;
        let mapping = |which| prepare::mapping(which, &cache).map_err(lockfile_error);
        if args.runtime == RuntimeArg::Python {
            Box::new(Python::isolated(mapping(prepare::Runtime::Python)?))
        } else {
            Box::new(Typescript::isolated(mapping(prepare::Runtime::Typescript)?))
        }
    };
    // No external runtime runs here, at any tier.
    #[cfg(not(unix))]
    let rt = runtime::registry(opts.runtime);
    let mut report = demo::run_with(&*rt, &fixture, &expected, &opts)?;
    report.run.trust_tier = TrustTier::Isolated;
    report.run.containment_note = ISOLATED_NOTE.into();
    Ok(report)
}

fn lockfile_error(e: io::Error) -> CliError {
    CliError::new(ErrorCode::IoError, e.to_string()).in_command("prepare")
}

fn prepare_deps(
    args: &PrepareArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, CliError> {
    let location = Location::from_env()?;
    if args.apply {
        runtime::recover(err);
        runtime::note_recovered(err);
    }
    let source = args.runtime.source();
    if !args.apply {
        let plan = prepare::preview(args.runtime, &source, &location.cache);
        return write_report(out, &plan.map_err(lockfile_error)?, "preview", 0);
    }
    #[cfg(unix)]
    {
        Ok(prepare::apply(args.runtime, &source, &location, out, err))
    }
    #[cfg(not(unix))]
    {
        let _ = writeln!(err, "error: preparation needs Linux");
        Ok(2)
    }
}

pub fn execute(args: &DemoArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<u8, CliError> {
    if let Some(path) = &args.output
        && fs::symlink_metadata(path).is_ok()
    {
        return Err(io_error(path, &ErrorKind::AlreadyExists.into()));
    }
    if args.tier.is_some() && args.runtime == RuntimeArg::Native {
        return Err(CliError::new(
            ErrorCode::TierNotApplicable,
            "--tier does not apply to the native runtime",
        ));
    }
    if args.replay.is_none() && args.runtime != RuntimeArg::Native {
        source(args)?;
        // Both tiers journal under the store, so a bad store location is one error for both.
        Location::from_env()?;
        runtime::recover(err);
    }
    let report = match &args.replay {
        Some(path) => replay::load(path),
        None if args.tier == Some(TierArg::Isolated) => run_isolated(args),
        None => source(args).and_then(|source| Ok(demo::run_in(&args.options(), &source)?)),
    };
    let recorded = report.as_ref().is_ok_and(|r| r.run.execution.is_some());
    let delivered = report.and_then(|report| {
        let color = color_for(
            args,
            io::stdout().is_terminal(),
            std::env::var_os("NO_COLOR").as_deref(),
        );
        let delivery = Delivery {
            format: args.format(),
            color,
            output: args.output.as_deref(),
        };
        deliver(&report, &delivery, out, err)
    });
    // The recovery count is in the report's execution record. Whenever that is not shown to the
    // user (no record, an error, a cancel), stderr carries it.
    if !recorded || !matches!(delivered, Ok(code) if code != 130) {
        runtime::note_recovered(err);
    }
    delivered
}

/// Gives `e` the command unless it names its own, as a `prepare` error does.
fn named(e: CliError, command: &'static str) -> CliError {
    if e.command.is_some() {
        e
    } else {
        e.in_command(command)
    }
}

/// The setup command of a line that clap refused.
fn setup_command(argv: &[OsString]) -> Option<&'static str> {
    let word = |i: usize| argv.get(i).and_then(|a| a.to_str()).unwrap_or_default();
    // The subcommand may follow flags (`install --host x update`).
    let action = cli::action_at(argv).map_or("", word);
    Some(match (word(1), action) {
        ("doctor", _) => "doctor",
        ("init", _) => "init",
        ("install", "update") => "install update",
        ("install", "rollback") => "install rollback",
        ("install", "repair") => "install repair",
        ("install", "uninstall") => "install uninstall",
        ("install", _) => "install",
        ("config", "explain") => "config explain",
        ("config", "approve") => "config approve",
        ("config", _) => "config",
        _ => return None,
    })
}

pub fn run() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().collect();
    let (mut out, mut err) = (io::stdout().lock(), io::stderr().lock());
    let cli = match Cli::try_parse_from(&argv) {
        Ok(cli) => cli,
        Err(e) if !e.use_stderr() => {
            let _ = e.print();
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            let mut error = CliError::from_clap(&e);
            for command in ["snapshot", "cache", "data"] {
                if argv.get(1).is_some_and(|a| a == command) {
                    error = error.in_command(command);
                }
            }
            if argv.get(1).is_some_and(|a| a == "demo")
                && argv.get(2).is_some_and(|a| a == "prepare")
            {
                error = error.in_command("prepare");
            }
            if let Some(command) = setup_command(&argv) {
                error = error.in_command(command);
            }
            error.print(cli::wants_json(&argv), &mut err);
            return ExitCode::from(EXIT_INVALID);
        }
    };
    if let Some(error) = cli.command.overridden_flag(&argv) {
        error.print(cli::wants_json(&argv), &mut err);
        return ExitCode::from(error.code.exit_code());
    }
    let (result, format) = match &cli.command {
        Command::Demo(args) => {
            // Only the demo polls the flag; elsewhere a signal must end the process at once.
            runtime::cancel_install();
            match &args.command {
                Some(DemoCommand::Prepare(prepare)) => {
                    (prepare_deps(prepare, &mut out, &mut err), Format::Text)
                }
                None => (execute(args, &mut out, &mut err), args.format()),
            }
        }
        Command::Snapshot(args) => (
            snapshot_cmd::execute(args, &mut out).map_err(|e| e.in_command("snapshot")),
            args.format(),
        ),
        Command::Cache(args) => (
            cache_cmd::execute(args, &mut out).map_err(|e| e.in_command("cache")),
            args.format(),
        ),
        Command::Data(args) => (
            data_cmd::execute(args, &mut out).map_err(|e| e.in_command("data")),
            args.format(),
        ),
        Command::Doctor(args) => (
            setup::doctor::execute(args, &mut out, &mut err).map_err(|e| named(e, "doctor")),
            args.format(),
        ),
        Command::Init(args) => (
            setup::init::execute(args, &mut out, &mut err).map_err(|e| named(e, "init")),
            args.format(),
        ),
        Command::Install(args) => {
            let result = match args.action {
                None => setup::install::execute(args, &mut out, &mut err),
                Some(_) => setup::lifecycle::execute(args, &mut out, &mut err),
            };
            (
                result.map_err(|e| named(e, args.command_name())),
                args.format(),
            )
        }
        Command::Config(args) => {
            let result = match args.action {
                ConfigAction::Explain { .. } => {
                    setup::config_cmd::explain(args, &mut out, &mut err)
                }
                ConfigAction::Approve => setup::config_cmd::approve(args, &mut out, &mut err),
            };
            (
                result.map_err(|e| named(e, args.command_name())),
                args.format(),
            )
        }
    };
    ExitCode::from(result.unwrap_or_else(|e| {
        e.print(format == Format::Json, &mut err);
        e.code.exit_code()
    }))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn refusal_remedies_print_on_stderr() {
        use blindhunk_core::report::{Backend, Execution, Refusal, RefusalCode, TrustTier};
        let opts = demo::Options {
            runtime: blindhunk_core::report::RuntimeKind::NativeBuiltin,
            stages: demo::StageKind::ALL.to_vec(),
            variant: "standard".into(),
        };
        let mut report = demo::run_in(&opts, &FixtureSource::Embedded).unwrap();
        let refusal = |code, remedy: &str| Refusal {
            code,
            remedy: remedy.into(),
            diagnostics: Vec::new(),
        };
        report.run.execution = Some(Execution {
            tier: TrustTier::TrustedLocal,
            backend: Backend::Local,
            image: None,
            caps: Vec::new(),
            capability_check: None,
            containment_note: String::new(),
            refusals: vec![
                refusal(
                    RefusalCode::UnsupportedPlatform,
                    "use Linux\x1b[0m\nforged: line",
                ),
                refusal(
                    RefusalCode::UnsupportedPlatform,
                    "use Linux\x1b[0m\nforged: line",
                ),
                refusal(RefusalCode::IsolationRequired, "rerun with --tier isolated"),
                refusal(
                    RefusalCode::IsolationUnavailable,
                    "run blindhunk demo prepare",
                ),
            ],
            residual_risks: Vec::new(),
            recovered_runs: 0,
        });
        let printed = |format| {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            emit(&report, format, &mut out, &mut err);
            String::from_utf8(err).unwrap()
        };
        let program = std::env::args().next().unwrap();
        assert_eq!(
            printed(Format::Text),
            format!(
                "refused: unsupported_platform: use Linux\\u{{1b}}[0m\\u{{a}}forged: line\nrefused: isolation_required: rerun with --tier isolated\nrefused: isolation_unavailable: run {program} demo prepare\n"
            )
        );
        assert!(render::json(&report).contains("run blindhunk demo prepare"));
        assert_eq!(printed(Format::Json), "");
    }

    #[test]
    fn named_keeps_a_command_and_fills_a_missing_one() {
        let error = || CliError::new(ErrorCode::IoError, "x");
        let prepare = named(error().in_command("prepare"), "doctor");
        assert_eq!(prepare.command, Some("prepare"));
        assert_eq!(named(error(), "doctor").command, Some("doctor"));
    }

    #[test]
    fn write_new_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        fs::write(&path, b"keep").unwrap();
        let e = write_new(&path, "new").unwrap_err();
        assert_eq!(e.code, ErrorCode::OutputExists);
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        fs::remove_file(&path).unwrap();
        assert!(!write_new(&path, "new").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn remove_created_spares_a_swapped_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let mine = File::create_new(&path).unwrap();
        remove_created(&path, &mine);
        assert!(!path.exists(), "own file is removed");
        let mine = File::create_new(&path).unwrap();
        fs::rename(&path, dir.path().join("moved")).unwrap();
        fs::write(&path, b"other").unwrap();
        remove_created(&path, &mine);
        assert_eq!(fs::read(&path).unwrap(), b"other", "another file survives");
    }
}
