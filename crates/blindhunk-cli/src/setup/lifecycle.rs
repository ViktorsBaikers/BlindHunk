//! `blindhunk install update|rollback|repair|uninstall`.

use std::io::Write;

use crate::cli::{CliError, ErrorCode, InstallArgs};

pub fn execute(
    args: &InstallArgs,
    _out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8, CliError> {
    Err(CliError::new(
        ErrorCode::InvalidArgument,
        format!("`blindhunk {}` is not built yet", args.command_name()),
    ))
}
