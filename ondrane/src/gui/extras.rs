//! Casting to Chromecasts, and the runtime state that is not part of the
//! persisted settings.

use super::*;
use crate::options::Apply;

#[derive(Default)]
pub struct Extras {
    pub pending_apply: Option<(Apply, Instant)>,
    /// Restart the next media at this time (ms), paused or not.
    pub start_override: Option<(i64, bool)>,
    /// Errors (title, text) waiting to be shown.
    pub errors: Vec<(String, String)>,
    pub last_error: Option<((String, String), Instant)>,
    /// The Chromecast playback is sent to, found on the network or typed in
    /// the settings (label, address, port).
    pub cast_ip: Option<(String, String, u16)>,
    /// Chromecasts found by `mdns::discover`, and when the last search started.
    pub lan_casts: Vec<crate::mdns::CastDevice>,
    pub lan_scan: Option<Instant>,
    /// Where playback was when casting started, to resume locally if the
    /// device cannot be reached.
    pub cast_from: Option<(usize, i64)>,
    pub resized_once: bool,
    pub services: Option<super::window::Services>,
    pub pending_update: Option<crate::update::AvailableUpdate>,
}

/// IP address of this computer on the local network.
pub fn local_ip() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:9")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into())
}

impl Controller {
    /// Media option that sends playback to the chosen Chromecast.
    pub(super) fn cast_option(&self) -> Option<String> {
        self.x
            .borrow()
            .cast_ip
            .as_ref()
            .map(|(_, ip, port)| format!(":sout=#chromecast{{ip={ip},port={port}}}"))
    }

    /// Search the network for Chromecasts (at most every 20 s).
    pub(super) fn scan_lan_casts(&self) {
        if !self.st.borrow().settings.ob("cast.discover") {
            return;
        }
        {
            let mut x = self.x.borrow_mut();
            if x.lan_scan
                .is_some_and(|t| t.elapsed() < Duration::from_secs(20))
            {
                return;
            }
            x.lan_scan = Some(Instant::now());
        }
        background(
            || crate::mdns::discover(Duration::from_secs(3)),
            |c, found| c.x.borrow_mut().lan_casts = found,
        );
    }

    /// Name of the device playback is sent to, if any.
    pub(super) fn cast_name(&self) -> Option<String> {
        self.x.borrow().cast_ip.as_ref().map(|c| c.0.clone())
    }

    /// Entries of the "Cast" menu: command, label, current.
    pub(super) fn cast_entries(&self) -> Vec<(String, String, bool)> {
        let x = self.x.borrow();
        let sending_to = |ip: &str, port: u16| {
            x.cast_ip
                .as_ref()
                .is_some_and(|(_, i, p)| i == ip && *p == port)
        };
        let mut v = vec![(
            "cast:local".to_string(),
            tr("This computer"),
            x.cast_ip.is_none(),
        )];
        for (i, d) in x.lan_casts.iter().enumerate() {
            v.push((
                format!("cast:lan:{i}"),
                format!("{} (Chromecast)", d.name),
                sending_to(&d.ip.to_string(), d.port),
            ));
        }
        let ip = self.st.borrow().settings.os("cast.ip");
        if !ip.trim().is_empty() {
            v.push((
                "cast:ip".to_string(),
                tr_fmt("Chromecast at {}", &[ip.trim()]),
                sending_to(ip.trim(), 8009),
            ));
        }
        v
    }

    /// Play on "local", "ip" (the address of the settings) or "lan:N".
    pub(super) fn cast_to(self: &Rc<Self>, arg: &str) {
        let device = if arg == "ip" {
            let ip = self.st.borrow().settings.os("cast.ip").trim().to_string();
            (!ip.is_empty()).then(|| (ip.clone(), ip, 8009))
        } else {
            arg.strip_prefix("lan:")
                .and_then(|i| i.parse::<usize>().ok())
                .and_then(|i| {
                    let x = self.x.borrow();
                    let d = x.lan_casts.get(i)?;
                    Some((d.name.clone(), d.ip.to_string(), d.port))
                })
        };
        if device.is_none() && arg != "local" {
            return;
        }
        let name = device.as_ref().map(|d| d.0.clone());
        let from = self.playback_snapshot().map(|(idx, time, _)| (idx, time));
        {
            let mut x = self.x.borrow_mut();
            x.cast_from = from.filter(|_| device.is_some());
            x.cast_ip = device;
        }
        self.reload_media();
        self.refresh_toolbar();
        match name {
            Some(n) => self.toast(tr_fmt("Casting to {}", &[&n])),
            None => self.toast(tr("Playing on this computer")),
        }
    }
}
