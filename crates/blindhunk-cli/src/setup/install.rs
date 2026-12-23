//! `blindhunk install`: plan and apply.

use std::io::Write;

use crate::cli::{CliError, ErrorCode, InstallArgs};

pub fn execute(
    _args: &InstallArgs,
    _out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8, CliError> {
    Err(CliError::new(
        ErrorCode::InvalidArgument,
        "`blindhunk install` is not built yet",
    ))
}
