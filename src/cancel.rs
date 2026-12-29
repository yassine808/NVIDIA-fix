//! Cooperative cancellation for a recovery run.
//!
//! `process()` installs its token on the calling thread. Every ffmpeg/ffprobe
//! child spawned on that thread watches the token and is killed as soon as the
//! token is cancelled, so the desktop's Cancel button stops a long decode
//! without killing the app.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::errors::{NvidiaFixError, Result};

#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

thread_local! {
    static CURRENT: RefCell<Option<CancelToken>> = const { RefCell::new(None) };
}

/// Restores the previous token of this thread when dropped.
pub struct CancelGuard {
    previous: Option<CancelToken>,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        CURRENT.with(|slot| {
            *slot.borrow_mut() = self.previous.take();
        });
    }
}

/// Makes `token` the active cancel token for the current thread.
pub fn enter(token: Option<CancelToken>) -> CancelGuard {
    let previous = CURRENT.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), token));
    CancelGuard { previous }
}

pub fn current() -> Option<CancelToken> {
    CURRENT.with(|slot| slot.borrow().clone())
}

/// Fails with the cancelled error when the active token was cancelled.
pub fn check() -> Result<()> {
    match current() {
        Some(token) if token.is_cancelled() => Err(NvidiaFixError::cancelled()),
        _ => Ok(()),
    }
}
