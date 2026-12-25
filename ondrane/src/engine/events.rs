//! Player notifications, latched by the engine threads and read by the UI timer.

use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub struct PlayerEvents {
    error: AtomicBool,
    vout: AtomicBool,
}

impl PlayerEvents {
    pub(crate) fn error(&self) {
        self.error.store(true, Ordering::SeqCst);
    }
    pub(crate) fn video_started(&self) {
        self.vout.store(true, Ordering::SeqCst);
    }
    pub(crate) fn take(&self) -> Option<PlayerEvent> {
        if self.error.swap(false, Ordering::SeqCst) {
            return Some(PlayerEvent::Error);
        }
        if self.vout.swap(false, Ordering::SeqCst) {
            return Some(PlayerEvent::VideoStarted);
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerEvent {
    /// The media could not be opened or decoded.
    Error,
    /// The first video frame was shown (the video size is known).
    VideoStarted,
}
