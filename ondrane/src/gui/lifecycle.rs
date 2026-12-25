//! Engine lifecycle: creating the player, restarting the engine when an
//! engine option changes, reopening the current media when a per-media
//! option changes, player events (errors, video size) and error dialogs.

use super::*;
use crate::engine::PlayerEvent;
use crate::options::Apply;

impl Controller {
    /// Pick up the background engine start once it has finished: create the
    /// player, then open what was given on the command line.
    pub(super) fn poll_engine_load(self: &Rc<Self>) {
        let result = {
            let rx = self.engine_rx.borrow();
            let Some(rx) = rx.as_ref() else { return };
            match rx.try_recv() {
                Ok(r) => r,
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
            }
        };
        *self.engine_rx.borrow_mut() = None;
        let w = self.ui();
        let a = w.global::<AppState>();
        {
            if let Some(engine) = result {
                a.set_about_engine(ss(engine.version()));
                *self.engine.borrow_mut() = Some(engine);
                let poster_dir = self.st.borrow().thumbs.cache_dir().join("posters");
                let _ = self
                    .posters
                    .set(PosterWorker::new(poster_dir, |media, file| {
                        post(move |c| c.poster_ready(media, file));
                    }));
                self.attach_engine();
                if let Some(p) = self.player() {
                    let max = a.get_max_volume();
                    p.set_volume(a.get_volume().min(max));
                }
                self.scan_lan_casts();
            }
        }
        a.set_engine_ok(self.player().is_some());
        if self.player().is_none() {
            self.toast(tr("The playback engine could not start"));
            return;
        }
        if let Some((targets, subtitle)) = self.startup_media.borrow_mut().take() {
            if !targets.is_empty() {
                self.open_targets(targets, false);
                if let (Some(sub), Some(p)) = (subtitle, self.player()) {
                    let _ = p.add_subtitle_file(&sub);
                }
            }
        }
    }

    /// A playback action was requested but there is no player (yet).
    pub(super) fn playback_unavailable(&self) {
        if self.engine_rx.borrow().is_some() {
            self.toast(tr("Starting the playback engine…"));
        } else {
            self.show_error(
                &tr("Playback not available"),
                &tr("The playback engine could not start."),
            );
        }
    }

    /// Create the player of the current engine and connect its frames and
    /// events to the UI.
    pub(super) fn attach_engine(self: &Rc<Self>) {
        let engine = self.engine.borrow();
        let Some(e) = engine.as_ref() else {
            *self.player.borrow_mut() = None;
            return;
        };
        let embedded = self.st.borrow().settings.app.interface.embedded_video;
        let player = match e.create_player_with(embedded) {
            Ok(p) => Rc::new(p),
            Err(err) => {
                eprintln!("cannot create the player: {err}");
                return;
            }
        };
        drop(engine);
        if embedded {
            install_frame_sink(&player);
        }
        *self.player.borrow_mut() = Some(player);
        self.apply_output_device();
        self.apply_subtitle_style();
    }

    /// Subtitle look (Settings › Subtitles): size, colour, weight, outline.
    pub(super) fn apply_subtitle_style(&self) {
        let st = self.st.borrow();
        let s = &st.settings;
        let w = self.ui();
        let a = w.global::<AppState>();
        let scale = if s.oi("sub.size-mode") == 1 {
            (s.of("sub.size-px") / 32.0) as f32
        } else {
            [1.0, 0.75, 0.85, 1.0, 1.3, 1.8][s.oi("sub.size").clamp(0, 5) as usize]
        };
        a.set_subtitle_scale(scale.clamp(0.3, 4.0));
        a.set_subtitle_bold(s.ob("sub.bold"));
        let opacity = (s.of("sub.opacity") / 100.0).clamp(0.0, 1.0) as f32;
        a.set_subtitle_color(hex_color(&s.os("sub.color")).with_alpha(opacity));
        a.set_subtitle_outline_color(hex_color(&s.os("sub.outline-color")).with_alpha(opacity));
        a.set_subtitle_outline([0.0, 1.5, 2.5, 4.0][s.oi("sub.outline").clamp(0, 3) as usize]);
    }

    /// Audio device and speaker layout ("Output device", "Speaker setup").
    pub(super) fn apply_output_device(&self) {
        let Some(p) = self.player() else { return };
        let st = self.st.borrow();
        p.set_audio_device(&st.settings.os("audio.device"));
        p.set_audio_channel(st.settings.oi("audio.speakers") as i32);
    }

    /// Apply a changed option once the user stops dragging (debounced).
    pub(super) fn schedule_apply(&self, apply: Apply) {
        let mut x = self.x.borrow_mut();
        let rank = |a: Apply| match a {
            Apply::App => 0,
            Apply::Media => 1,
            Apply::Engine => 2,
        };
        let keep = x.pending_apply.map(|(a, _)| a).unwrap_or(Apply::App);
        let next = if rank(apply) >= rank(keep) {
            apply
        } else {
            keep
        };
        x.pending_apply = Some((next, Instant::now() + Duration::from_millis(700)));
    }

    pub(super) fn run_pending_apply(self: &Rc<Self>) {
        let due = {
            let x = self.x.borrow();
            match x.pending_apply {
                Some((a, at)) if Instant::now() >= at => Some(a),
                _ => None,
            }
        };
        let Some(apply) = due else { return };
        self.x.borrow_mut().pending_apply = None;
        match apply {
            Apply::Engine => self.restart_engine(),
            Apply::Media => self.reload_media(),
            Apply::App => {}
        }
    }

    /// Current media, time and play state, to restore after a reopen.
    pub(super) fn playback_snapshot(&self) -> Option<(usize, i64, bool)> {
        let p = self.player()?;
        let st = self.st.borrow();
        let idx = st.index?;
        st.current.as_ref()?;
        if st.ended {
            return None;
        }
        Some((idx, p.time_ms(), p.state() != PlaybackState::Paused))
    }

    /// Reopen the current media at the same time (per-media options and
    /// casting apply when a media is opened).
    pub fn reload_media(self: &Rc<Self>) {
        let Some((idx, time, playing)) = self.playback_snapshot() else {
            return;
        };
        self.x.borrow_mut().start_override = Some((time, !playing));
        self.play_index(idx);
    }

    /// Recreate the engine and the player, and resume playback.
    pub fn restart_engine(self: &Rc<Self>) {
        let snap = self.playback_snapshot();
        self.save_progress();
        let volume = self.player().map(|p| p.volume());
        *self.player.borrow_mut() = None;
        *self.engine.borrow_mut() = None;
        match MediaEngine::load() {
            Ok(e) => *self.engine.borrow_mut() = Some(e),
            Err(err) => {
                self.toast(tr_fmt(
                    "The playback engine could not restart: {}",
                    &[&err.to_string()],
                ));
                return;
            }
        }
        self.attach_engine();
        if let (Some(p), Some(v)) = (self.player(), volume) {
            p.set_volume(v);
        }
        self.scan_lan_casts();
        if let Some((idx, time, playing)) = snap {
            self.x.borrow_mut().start_override = Some((time, !playing));
            self.play_index(idx);
        }
    }

    /// Player notifications, polled by the UI timer.
    pub(super) fn poll_player_events(self: &Rc<Self>) {
        let Some(p) = self.player() else { return };
        while let Some(ev) = p.take_event() {
            match ev {
                PlayerEvent::Error if self.cast_name().is_some() => {
                    let name = self.cast_name().unwrap_or_default();
                    let resume = {
                        let mut x = self.x.borrow_mut();
                        x.cast_ip = None;
                        x.cast_from.take()
                    };
                    self.show_error(
                        &tr("Cast failed"),
                        &tr_fmt(
                            "Could not reach {}. Playback continues on this computer.",
                            &[&name],
                        ),
                    );
                    if let Some((idx, time)) = resume {
                        self.x.borrow_mut().start_override = Some((time, false));
                        self.play_index(idx);
                    }
                    self.refresh_toolbar();
                }
                PlayerEvent::Error => {
                    let name = self
                        .st
                        .borrow()
                        .current
                        .as_deref()
                        .map(library::display_name)
                        .unwrap_or_default();
                    self.show_error(
                        &tr("Playback error"),
                        &tr_fmt("Could not open or decode \"{}\".", &[&name]),
                    );
                }
                PlayerEvent::VideoStarted => self.on_video_started(),
            }
        }
    }

    // --------------------------------------------------------- dialogs

    /// An error for the user: a dialog when "Show confirmation and error
    /// dialogs" is on, a toast otherwise.
    pub fn show_error(&self, title: &str, text: &str) {
        if self.st.borrow().settings.app.global.show_error_dialogs {
            self.queue_error(title, text);
        } else {
            self.toast(format!("{title}: {text}"));
        }
    }

    fn queue_error(&self, title: &str, text: &str) {
        {
            let mut x = self.x.borrow_mut();
            let error = (title.to_string(), text.to_string());
            // the engine may repeat some errors (e.g. a missing audio device)
            let repeated = x.errors.contains(&error)
                || x.last_error
                    .as_ref()
                    .is_some_and(|(e, at)| *e == error && at.elapsed() < Duration::from_secs(60));
            x.last_error = Some((error.clone(), Instant::now()));
            if repeated {
                return;
            }
            x.errors.push(error);
        }
        self.show_next_error();
    }

    /// Show the oldest pending error (or close the popup).
    pub(super) fn show_next_error(&self) {
        let w = self.ui();
        let a = w.global::<AppState>();
        let first = self.x.borrow().errors.first().cloned();
        let Some((title, text)) = first else {
            if a.get_dialog() == 8 {
                a.set_dialog(0);
            }
            return;
        };
        a.set_error_title(ss(title));
        a.set_error_text(ss(text));
        if a.get_dialog() == 0 || a.get_dialog() == 8 {
            a.set_dialog(8);
        }
    }

    /// The user read the shown error.
    pub(super) fn close_error(&self) {
        {
            let mut x = self.x.borrow_mut();
            if !x.errors.is_empty() {
                x.errors.remove(0);
            }
        }
        self.ui().global::<AppState>().set_dialog(0);
        self.show_next_error();
    }
}

/// Copy decoded frames into the `frame` image of the UI (at most one pending
/// UI update at a time; newer frames replace the waiting one).
fn install_frame_sink(p: &MediaPlayer) {
    type FrameSlot = Arc<Mutex<(Option<SharedPixelBuffer<Rgba8Pixel>>, bool)>>;
    let slot: FrameSlot = Arc::new(Mutex::new((None, false)));
    let epoch = p.frame_epoch.clone();
    p.set_video_callback(move |w, h, bytes| {
        if w == 0 || h == 0 || bytes.len() != w as usize * h as usize * 4 {
            return;
        }
        let Ok(mut s) = slot.lock() else { return };
        // One copy from the engine, then transfer ownership to the UI; replace stale frames.
        s.0 = Some(SharedPixelBuffer::clone_from_slice(bytes, w, h));
        if !s.1 {
            s.1 = true;
            let slot3 = slot.clone();
            let epoch2 = epoch.clone();
            let serial = epoch.load(std::sync::atomic::Ordering::SeqCst);
            if slint::invoke_from_event_loop(move || {
                let frame = {
                    let Ok(mut s) = slot3.lock() else { return };
                    s.1 = false;
                    s.0.take()
                };
                let Some(frame) = frame else { return };
                with_app(|c| {
                    let Some(player) = c.player() else { return };
                    if !Arc::ptr_eq(&player.frame_epoch, &epoch2)
                        || epoch2.load(std::sync::atomic::Ordering::SeqCst) != serial
                    {
                        return;
                    }
                    let w = c.ui();
                    let a = w.global::<AppState>();
                    if a.get_has_media() && !a.get_audio_mode() {
                        a.set_frame(Image::from_rgba8(frame));
                        a.set_has_frame(true);
                    }
                });
            })
            .is_err()
            {
                s.1 = false;
            }
        }
    });
}

/// "#RRGGBB" → colour (white when invalid).
fn hex_color(s: &str) -> slint::Color {
    let v = crate::options::color_int(s);
    slint::Color::from_rgb_u8((v >> 16) as u8, (v >> 8) as u8, v as u8)
}
