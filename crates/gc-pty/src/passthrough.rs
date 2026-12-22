//! What the proxy falls back to when the suggestion path panics: forward
//! bytes both ways, touch nothing, and leave completions off until the next
//! session.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::crash;
use crate::handler::InputHandler;

pub(crate) struct Passthrough {
    engaged: AtomicBool,
    handler: Arc<Mutex<InputHandler>>,
}

impl Passthrough {
    pub(crate) fn new(handler: Arc<Mutex<InputHandler>>) -> Self {
        Self {
            engaged: AtomicBool::new(false),
            handler,
        }
    }

    pub(crate) fn is_engaged(&self) -> bool {
        self.engaged.load(Ordering::Acquire)
    }

    /// Give up on completions because `component` panicked, or found a lock
    /// poisoned by whoever did. The caller must not hold the handler lock.
    pub(crate) fn engage(&self, component: &'static str) {
        if !self.engaged.swap(true, Ordering::AcqRel) {
            tracing::error!(
                component,
                "the suggestion path crashed; completions are off for the rest of this \
                 session (see `ghost-complete crash-log`)"
            );
        }
        self.take_down_popup();
    }

    /// Clear the popup, if one is still on screen, and make sure none is drawn
    /// again. The handler lock orders this after any render in progress.
    pub(crate) fn take_down_popup(&self) {
        let mut handler = self.handler.lock().unwrap_or_else(PoisonError::into_inner);
        // A panic may have left the handler in any state.
        let _ = crash::contain("popup teardown", || handler.retire());
        let mut stdout = std::io::stdout().lock();
        let _ = stdout
            .write_all(&crash::take_terminal_cleanup())
            .and_then(|()| stdout.flush());
    }
}
