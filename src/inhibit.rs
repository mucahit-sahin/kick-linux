//! Keeps the system awake while a stream or video is playing.
//!
//! Two complementary D-Bus inhibitors are used:
//!
//! - `org.freedesktop.ScreenSaver.Inhibit` (session bus): the standard way for
//!   media players to stop both screen blanking and suspend on GNOME/KDE.
//! - `org.freedesktop.login1.Manager.Inhibit("sleep", ...)` (system bus): a
//!   direct suspend lock that does not depend on a desktop's screensaver
//!   service. A session that is not allowed to block sleep simply skips it.
//!
//! Both locks are released when playback stops or the app exits. Missing D-Bus
//! services or denied requests are ignored: staying awake is a convenience,
//! never a requirement for playback.

use gio::prelude::*;
use glib::variant::{FromVariant, Handle};
use gtk::gio;
use gtk::glib;
use std::cell::{Cell, RefCell};
use std::os::fd::OwnedFd;

const APP_ID: &str = "io.github.kicklite.KickLite";
const REASON: &str = "Watching a Kick stream or replay";
const TIMEOUT_MS: i32 = 2000;

/// Holds (and releases) the sleep inhibitors for the app.
///
/// `set_playing` is meant to be called from the UI tick; it only talks to
/// D-Bus when the desired state actually changes.
#[derive(Default)]
pub struct SleepInhibitor {
    playing: Cell<bool>,
    held: RefCell<Held>,
}

#[derive(Default)]
struct Held {
    /// Cookie from `org.freedesktop.ScreenSaver.Inhibit`.
    screensaver: Option<u32>,
    /// fd from logind's `Inhibit("sleep", ...)`; the lock lives while it is open.
    sleep_fd: Option<OwnedFd>,
}

impl SleepInhibitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enables or disables the inhibitors. `true` means at least one stream is
    /// actively playing (full view or a mini player).
    pub fn set_playing(&self, playing: bool) {
        if self.playing.replace(playing) == playing {
            return;
        }
        if playing {
            let mut held = self.held.borrow_mut();
            held.screensaver = screensaver_inhibit();
            held.sleep_fd = logind_inhibit();
        } else {
            self.release();
        }
    }

    fn release(&self) {
        let old = std::mem::take(&mut *self.held.borrow_mut());
        if let Some(cookie) = old.screensaver {
            screensaver_uninhibit(cookie);
        }
        // Dropping the OwnedFd closes it and releases the logind lock.
    }
}

impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        self.release();
    }
}

fn session_bus() -> Option<gio::DBusConnection> {
    gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()
}

fn system_bus() -> Option<gio::DBusConnection> {
    gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).ok()
}

/// Session-bus screensaver inhibitor. Returns its cookie when acquired.
fn screensaver_inhibit() -> Option<u32> {
    let bus = session_bus()?;
    let params = glib::Variant::from((APP_ID, REASON));
    let reply_type = glib::VariantTy::new("(u)").ok()?;
    let reply = bus
        .call_sync(
            Some("org.freedesktop.ScreenSaver"),
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
            "Inhibit",
            Some(&params),
            Some(reply_type),
            gio::DBusCallFlags::NONE,
            TIMEOUT_MS,
            gio::Cancellable::NONE,
        )
        .ok()?;
    reply.child_value(0).get::<u32>()
}

fn screensaver_uninhibit(cookie: u32) {
    let Some(bus) = session_bus() else {
        return;
    };
    // D-Bus method arguments must be a tuple, even for a single argument.
    let params = glib::Variant::from((cookie,));
    let _ = bus.call_sync(
        Some("org.freedesktop.ScreenSaver"),
        "/org/freedesktop/ScreenSaver",
        "org.freedesktop.ScreenSaver",
        "UnInhibit",
        Some(&params),
        None,
        gio::DBusCallFlags::NONE,
        TIMEOUT_MS,
        gio::Cancellable::NONE,
    );
}

/// System-bus suspend inhibitor. logind returns a `h` handle which is an index
/// into the reply's Unix fd list, not a plain fd; `get` duplicates it into an
/// `OwnedFd` that keeps the lock until it is dropped.
fn logind_inhibit() -> Option<OwnedFd> {
    let bus = system_bus()?;
    let params = glib::Variant::from(("sleep", APP_ID, REASON, "block"));
    let reply_type = glib::VariantTy::new("(h)").ok()?;
    let (reply, fd_list) = bus
        .call_with_unix_fd_list_sync(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "Inhibit",
            Some(&params),
            Some(reply_type),
            gio::DBusCallFlags::NONE,
            TIMEOUT_MS,
            None::<&gio::UnixFDList>,
            gio::Cancellable::NONE,
        )
        .ok()?;
    let index = Handle::from_variant(&reply.child_value(0))?.0;
    fd_list?.get(index).ok()
}
