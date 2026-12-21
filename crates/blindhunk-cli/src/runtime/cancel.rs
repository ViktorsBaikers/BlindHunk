use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);
static INSTALL: Once = Once::new();

extern "C" fn on_sigint(_: libc::c_int) {
    REQUESTED.store(true, Ordering::SeqCst);
}

/// Idempotent; routes SIGINT to the cancel flag so the runner can clean up before exit 130.
pub fn install() {
    INSTALL.call_once(|| {
        // SAFETY: `sigaction` is zero-initialised, then given an async-signal-safe handler
        // (one atomic store); the pointers passed outlive the call.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_sigint as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            let rc = libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
            debug_assert_eq!(rc, 0, "sigaction(SIGINT) failed");
        }
    });
}

pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}
