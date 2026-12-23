//! `blindhunk doctor`.

use std::io::Write;

use crate::cli::{CliError, DoctorArgs, ErrorCode};

pub fn execute(
    _args: &DoctorArgs,
    _out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8, CliError> {
    Err(CliError::new(
        ErrorCode::InvalidArgument,
        "`blindhunk doctor` is not built yet",
    ))
}
