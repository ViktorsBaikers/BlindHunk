//! SIGINT and SIGTERM cancellation flag.

use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);
static INSTALL: Once = Once::new();

/// The first signal sets the flag so the runner can clean up. A second one means the cleanup is
/// stuck or unwanted: the default action is restored and the signal raised again.
extern "C" fn on_signal(signal: libc::c_int) {
    if REQUESTED.swap(true, Ordering::SeqCst) {
        // SAFETY: `signal` and `raise` are async-signal-safe.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
}

/// Idempotent; routes SIGINT and SIGTERM to the flag. System calls interrupted by the signal restart.
pub fn install() {
    INSTALL.call_once(|| {
        // SAFETY: `sigaction` is zero-initialised, then given an async-signal-safe handler (an
        // atomic swap and two signal-safe calls); the pointers passed outlive each call.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            for signal in [libc::SIGINT, libc::SIGTERM] {
                let rc = libc::sigaction(signal, &action, std::ptr::null_mut());
                debug_assert_eq!(rc, 0, "sigaction({signal}) failed");
            }
        }
    });
}

pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;

    const CASE: &str = "BH_CANCEL_CASE";

    /// Runs `name` in a child test process, so the global flag never latches in this one.
    fn in_child(name: &str) -> std::process::Output {
        Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture"])
            .env(CASE, "1")
            .output()
            .unwrap()
    }

    fn raise(signal: libc::c_int) {
        // SAFETY: `raise` only signals this thread, and the handler is installed.
        assert_eq!(unsafe { libc::raise(signal) }, 0);
    }

    #[test]
    fn sigterm_sets_flag() {
        if std::env::var_os(CASE).is_some() {
            install();
            assert!(!requested());
            raise(libc::SIGTERM);
            assert!(requested());
            return;
        }
        let out = in_child("cancel::tests::sigterm_sets_flag");
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{out:?}");
    }

    #[test]
    fn second_signal_restores_the_default_action() {
        if std::env::var_os(CASE).is_some() {
            install();
            raise(libc::SIGINT);
            assert!(requested());
            raise(libc::SIGINT);
            unreachable!("the second SIGINT must end the process");
        }
        let out = in_child("cancel::tests::second_signal_restores_the_default_action");
        assert_eq!(out.status.signal(), Some(libc::SIGINT), "{out:?}");
    }
}
