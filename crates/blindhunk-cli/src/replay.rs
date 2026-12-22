use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use blindhunk_core::report::{Replay, Report};
use serde_json::Value;

use crate::cli::{CliError, ErrorCode};

const MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Reads a stored report and marks it replayed; nothing is executed.
pub fn load(path: &Path) -> Result<Report, CliError> {
    let bad = |m: String| CliError::new(ErrorCode::InvalidReplay, m);
    let shown = path.display();
    let mut options = OpenOptions::new();
    options.read(true);
    // A FIFO would block `open` forever (and SIGINT cannot interrupt it); non-blocking opens it at once.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|e| bad(format!("cannot read `{shown}`: {e}")))?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(bad(format!("`{shown}` is not a regular file")));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| bad(format!("cannot read `{shown}`: {e}")))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(bad(format!("`{shown}` is larger than 16 MiB")));
    }
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|e| bad(format!("`{shown}` is not JSON: {e}")))?;
    if value.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err(bad(format!("`{shown}`: schema_version must be 1")));
    }
    let mut report: Report = serde_json::from_value(value)
        .map_err(|e| bad(format!("`{shown}` is not a report v1: {e}")))?;
    // A compact file under the cap can indent to far more than the memory to print it.
    if crate::render::indented_len(&report, MAX_BYTES).is_none() {
        return Err(bad(format!(
            "`{shown}` is larger than 16 MiB once indented"
        )));
    }
    report.replay = Some(Replay {
        source_run_id: report.run.run_id.clone(),
        replayed_at: crate::demo::rfc3339(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        ),
    });
    Ok(report)
}

/// First text line of a replayed report; stored text is untrusted, so controls are escaped.
pub fn banner(replay: &Replay) -> String {
    let id = crate::render::cell(&replay.source_run_id);
    format!("REPLAY of run {id} at {}\n", replay.replayed_at)
}
