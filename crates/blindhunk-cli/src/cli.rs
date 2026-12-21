use std::path::PathBuf;

use blindhunk_core::report::RuntimeKind;
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::demo::{Options, StageKind};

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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum RuntimeArg {
    Native,
    Python,
    Typescript,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Format {
    Text,
    Json,
}

#[derive(Args, Debug)]
#[command(after_help = "exit 0 = demonstration matched; per-stage verdicts are data")]
pub struct DemoArgs {
    #[arg(long, value_enum, default_value = "native")]
    pub runtime: RuntimeArg,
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
    #[arg(long)]
    pub no_color: bool,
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
