//! `blindhunk config explain|approve`.

use std::io::Write;

use crate::cli::{CliError, ConfigArgs, ErrorCode};

pub fn explain(
    _args: &ConfigArgs,
    _out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8, CliError> {
    Err(CliError::new(
        ErrorCode::InvalidArgument,
        "`blindhunk config explain` is not built yet",
    ))
}

pub fn approve(
    _args: &ConfigArgs,
    _out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8, CliError> {
    Err(CliError::new(
        ErrorCode::InvalidArgument,
        "`blindhunk config approve` is not built yet",
    ))
}
