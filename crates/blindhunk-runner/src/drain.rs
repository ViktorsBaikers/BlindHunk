//! The output reader both backends share.

use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Why a run whose output was not read to its end cannot be judged.
pub(crate) const CUT: &str =
    "the output was not read to its end: something else still holds it open";

const SLICE: Duration = Duration::from_millis(5);

/// Bounded reader: keeps at most `cap` bytes and flags the first byte beyond it.
pub(crate) struct Drain {
    buf: Arc<Mutex<Vec<u8>>>,
    exceeded: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl Drain {
    pub(crate) fn start(mut pipe: impl Read + Send + 'static, cap: u64) -> io::Result<Self> {
        let buf: Arc<Mutex<Vec<u8>>> = Arc::default();
        let exceeded: Arc<AtomicBool> = Arc::default();
        let ended: Arc<AtomicBool> = Arc::default();
        let (b, e, done) = (buf.clone(), exceeded.clone(), ended.clone());
        let handle = std::thread::Builder::new().spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                let n = match pipe.read(&mut chunk) {
                    Ok(0) => return done.store(true, Ordering::SeqCst),
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return,
                };
                let mut buf = b.lock().unwrap_or_else(PoisonError::into_inner);
                let room = usize::try_from(cap)
                    .unwrap_or(usize::MAX)
                    .saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..n.min(room)]);
                if n > room {
                    e.store(true, Ordering::SeqCst);
                }
            }
        })?;
        Ok(Self {
            buf,
            exceeded,
            ended,
            handle,
        })
    }

    pub(crate) fn exceeded(&self) -> bool {
        self.exceeded.load(Ordering::SeqCst)
    }

    /// Nothing more will be read.
    pub(crate) fn finished(&self) -> bool {
        self.handle.is_finished()
    }

    /// Waits until `end` for EOF (what wrote is gone, so it comes at once), then takes what was
    /// read, whether it passed the cap and whether it was read to its end. A pipe something else
    /// still holds keeps the reader alive, never the caller.
    pub(crate) fn finish(self, end: Instant) -> (Vec<u8>, bool, bool) {
        while !self.handle.is_finished() && Instant::now() < end {
            std::thread::sleep(SLICE);
        }
        let bytes = std::mem::take(&mut *self.buf.lock().unwrap_or_else(PoisonError::into_inner));
        let ended = self.ended.load(Ordering::SeqCst);
        (bytes, self.exceeded.load(Ordering::SeqCst), ended)
    }
}
