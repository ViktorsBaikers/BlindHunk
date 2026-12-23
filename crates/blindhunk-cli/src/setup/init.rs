//! `blindhunk init`.

use std::io::Write;

use crate::cli::{CliError, ErrorCode, InitArgs};

pub fn execute(
    _args: &InitArgs,
    _out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8, CliError> {
    Err(CliError::new(
        ErrorCode::InvalidArgument,
        "`blindhunk init` is not built yet",
    ))
}
