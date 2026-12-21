pub mod cli;
pub mod demo;
pub mod expect;
pub mod fixture;
pub mod native;
pub mod render;
pub mod runtime;

use std::io::{self, ErrorKind, Write};
use std::process::ExitCode;

use blindhunk_core::report::{CheckStatus, Report, State};
use clap::Parser;

use cli::{Cli, Command, DemoArgs, Format, RuntimeArg};
use fixture::{FixtureError, FixtureSource};

const EXIT_INVALID: u8 = 3;

/// Writes the report to `out`; a cancelled run prints nothing there and one line to `err`.
pub fn emit(report: &Report, format: Format, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    if report.demo_verdict.state == State::Cancelled {
        let skipped = report
            .matrix
            .cells
            .iter()
            .filter(|c| c.status == CheckStatus::Cancelled)
            .count();
        let _ = writeln!(err, "cancelled; {skipped} cells not run");
        return report.process_exit_code;
    }
    let body = match format {
        Format::Json => render::json(report),
        Format::Text => render::text(report),
    };
    match out.write_all(body.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => report.process_exit_code,
        Err(e) if e.kind() == ErrorKind::BrokenPipe => report.process_exit_code,
        Err(e) => {
            let _ = writeln!(err, "error: cannot write report: {e}");
            EXIT_INVALID
        }
    }
}

fn source(args: &DemoArgs) -> Result<FixtureSource, FixtureError> {
    match &args.fixture_dir {
        None => Ok(FixtureSource::Embedded),
        Some(_) if args.runtime != RuntimeArg::Native => Err(FixtureError(
            "--fixture-dir is native-only: python and typescript run only the bundled controlled fixtures".into(),
        )),
        Some(path) => FixtureSource::directory(path),
    }
}

pub fn run() -> ExitCode {
    runtime::cancel_install();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let code = if e.use_stderr() { EXIT_INVALID } else { 0 };
            let _ = e.print();
            return ExitCode::from(code);
        }
    };
    let Command::Demo(args) = cli.command;
    let (mut out, mut err) = (io::stdout().lock(), io::stderr().lock());
    ExitCode::from(
        match source(&args).and_then(|s| demo::run_in(&args.options(), &s)) {
            Ok(report) => emit(&report, args.format(), &mut out, &mut err),
            Err(e) => {
                let _ = writeln!(err, "error: {e}");
                EXIT_INVALID
            }
        },
    )
}
