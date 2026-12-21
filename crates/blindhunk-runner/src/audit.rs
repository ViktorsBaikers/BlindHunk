//! The runner's only spawn-log writer: one `<kind> <argv>` line per spawn, test builds only.

/// Appends one line to the file named by `BLINDHUNK_TEST_SPAWN_LOG`; does nothing in default builds.
#[cfg(any(test, feature = "test-hooks"))]
pub fn record(kind: &str, argv: &[String]) {
    use std::io::Write;
    let Some(path) = std::env::var_os("BLINDHUNK_TEST_SPAWN_LOG") else {
        return;
    };
    let line = format!("{kind} {}\n", argv.join(" "));
    // One `write_all` of a single buffer on an O_APPEND file is one atomic append.
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

#[cfg(not(any(test, feature = "test-hooks")))]
pub fn record(_kind: &str, _argv: &[String]) {}
