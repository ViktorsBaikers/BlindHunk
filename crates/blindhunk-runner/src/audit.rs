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
    // A lost line would make the zero counts the tests read from this log meaningless.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .expect("write the spawn log");
}

#[cfg(not(any(test, feature = "test-hooks")))]
pub fn record(_kind: &str, _argv: &[String]) {}

#[cfg(test)]
mod tests {
    use std::process::Command;

    #[test]
    fn a_spawn_log_that_cannot_be_written_panics() {
        const CASE: &str = "BH_AUDIT_CASE";
        if std::env::var_os(CASE).is_some() {
            return super::record("project", &[]);
        }
        let dir = tempfile::tempdir().unwrap();
        // A directory cannot be opened as the log. Only a child process has it set.
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["a_spawn_log_that_cannot_be_written_panics", "--nocapture"])
            .env(CASE, "1")
            .env("BLINDHUNK_TEST_SPAWN_LOG", dir.path())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && said.contains("write the spawn log"),
            "{said}"
        );
    }
}
