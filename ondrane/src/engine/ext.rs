//! Player notifications, plus the casting and interactive-dialog types the UI
//! still references. The pure-Rust engine reads local files only, so it never
//! asks for logins and has no renderer discovery yet.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::VlcEngine;

/// Asynchronous player notifications, latched by the engine threads and read
/// by the UI timer.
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
    /// Another application took the audio output (phone call, …).
    Corked,
    Uncorked,
    /// The media could not be opened or decoded.
    Error,
    /// The first video frame was shown (the video size is known).
    VideoStarted,
}

/// A cast target (Chromecast…).
pub struct RendererItem {
    pub name: String,
    pub kind: String,
}

/// Renderer discovery: never created by the pure-Rust engine.
pub struct RendererDiscovery {
    items: Vec<Arc<RendererItem>>,
}

impl RendererDiscovery {
    pub fn items(&self) -> Vec<Arc<RendererItem>> {
        self.items.clone()
    }
    pub fn take_changed(&self) -> bool {
        false
    }
}

/// Identifies a pending dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DialogId(usize);

#[derive(Debug, Clone)]
pub enum DialogEvent {
    Error {
        title: String,
        text: String,
    },
    Login {
        id: DialogId,
        title: String,
        text: String,
        username: String,
        ask_store: bool,
    },
    Question {
        id: DialogId,
        title: String,
        text: String,
        /// 0 normal, 1 warning, 2 critical
        severity: i32,
        cancel: String,
        action1: String,
        action2: String,
    },
    Progress {
        id: DialogId,
        title: String,
        text: String,
        position: f32,
        cancel: String,
    },
    Update {
        id: DialogId,
        text: String,
        position: f32,
    },
    Cancel {
        id: DialogId,
    },
}

impl VlcEngine {
    /// Extra interface modules belonged to libVLC.
    pub fn add_intf(&self, _name: &str) -> bool {
        false
    }
    pub fn set_dialog_handler(&self, _handler: impl Fn(DialogEvent) + Send + Sync + 'static) {}
    pub fn dialog_login(&self, _id: DialogId, _user: &str, _password: &str, _store: bool) {}
    pub fn dialog_action(&self, _id: DialogId, _action: i32) {}
    pub fn dialog_dismiss(&self, _id: DialogId) {}
    pub fn renderer_discovery(&self, _name: &str) -> Option<RendererDiscovery> {
        None
    }
}
