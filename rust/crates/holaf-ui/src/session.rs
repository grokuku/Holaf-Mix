//! "The **session** is ending" — telling a click on the X button from the close
//! request a logout or a shutdown sends.
//!
//! # The bug this module closes
//!
//! `ui_rust.tray_hide_on_close` is **on** by default, and that is wanted: *« la
//! croix quitte complètement le programme, moi je pensais que ça allait juste
//! fermer la fenêtre pour ne laisser que le tray icon »*.  So a close request
//! coming from the compositor hides the window and the app stays alive.
//!
//! At logout KWin sends **the very same** `xdg_toplevel.close` as the X button.
//! The app answered "cached dans le tray", the session then waited for its
//! timeout before killing the process: *« quand j'éteins mon ordi, Holaf-Mix ne se
//! coupe pas et bloque l'extinction »* — about 90 s of a dead machine per
//! shutdown.
//!
//! # Two nets, one verdict
//!
//! [`system_shutdown`] — read by [`crate::tray::close_action_for`], which then
//! forces `Quit` — is fed by two independent sources:
//!
//! 1. **logind's `PrepareForShutdown(bool)`** on the *system* bus (build with
//!    the `tray` feature, i.e. the shipped one — `zbus` is already linked for the
//!    tray icon, so this adds no dependency).  It is the authoritative signal:
//!    logind emits it as soon as a shutdown/reboot is *scheduled*, before it asks
//!    the sessions to end, i.e. before the compositor's close request can
//!    arrive.  A cancelled shutdown (`PrepareForShutdown(false)`) clears it
//!    again;
//! 2. **the gesture heuristic** ([`close_without_gesture`]): a close request that
//!    arrives more than [`USER_IDLE_WINDOW`] after the last mouse/keyboard/tray
//!    event cannot be a click on the X button.  It needs no D-Bus (CI, a
//!    container, a session bus only) and it also covers a **logout**: Plasma's
//!    "Log Out" closes the windows without a system-level `PrepareForShutdown`.
//!
//! The heuristic must never eat the wanted behaviour, and it cannot: closing the
//! window *is* a gesture (the click that raises `close_requested` resets the
//! clock — see `main.rs::HolafApp::last_gesture`), and the window is only hidden
//! while a tray icon really exists ([`crate::tray::available`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long after the last **user** gesture a close request may still be read as
/// "the user closed the window".
///
/// Wide on purpose: the shortest human sequence it must survive is
/// "move the mouse, click the X" (tens of milliseconds, and the click itself
/// resets the clock), while a compositor-issued close at logout comes after the
/// user has been in another application's menu for seconds at least.
pub const USER_IDLE_WINDOW: Duration = Duration::from_secs(5);

/// Set while an orderly shutdown/reboot is in progress (see the module docs).
static SYSTEM_SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Is a session shutdown/logout in progress?
///
/// `false` on a machine that never told us (no logind, no system bus, a plain
/// `kill`) — the gesture heuristic is what decides there.
pub fn system_shutdown() -> bool {
    SYSTEM_SHUTDOWN.load(Ordering::SeqCst)
}

/// **Pure**: is this close request a *session* close rather than the user
/// closing the window?
///
/// `since_last_gesture` is the age of the last mouse/keyboard/tray/MIDI event;
/// `logind_says_shutdown` is [`system_shutdown`] read once (passed in so the
/// rule is testable without a bus).
pub fn close_without_gesture(since_last_gesture: Duration, logind_says_shutdown: bool) -> bool {
    logind_says_shutdown || since_last_gesture >= USER_IDLE_WINDOW
}

/// Record that the session is (or is no longer) ending.
///
/// Only the D-Bus listener below calls this in the app; it is public so the
/// policy can be driven from a test without a system bus.
pub fn set_system_shutdown(preparing: bool) {
    let previous = SYSTEM_SHUTDOWN.swap(preparing, Ordering::SeqCst);
    if previous != preparing {
        if preparing {
            log::info!(
                "session: a shutdown is in progress - the window will quit on close, \
                 not hide to the tray"
            );
        } else {
            log::info!("session: the shutdown was cancelled");
        }
    }
}

/// Start listening for the session's own shutdown signal (no-op when this build
/// has no `zbus`, i.e. without the `tray` feature).
///
/// Never blocks, never panics: no system bus (a container, a CI runner, a bare
/// session bus) is a `debug` line, and the gesture heuristic carries on alone.
pub fn install() {
    #[cfg(feature = "tray")]
    logind::spawn();
    #[cfg(not(feature = "tray"))]
    log::debug!(
        "session: no logind listener in this build (feature `tray` is off) - \
         the gesture heuristic alone decides"
    );
}

/// The logind listener of the shipped build (`zbus`, the crate the tray icon
/// already links).
#[cfg(feature = "tray")]
mod logind {
    use std::thread;

    use super::set_system_shutdown;

    /// `org.freedesktop.login1`'s manager object (system bus).
    const DESTINATION: &str = "org.freedesktop.login1";
    const PATH: &str = "/org/freedesktop/login1";
    const INTERFACE: &str = "org.freedesktop.login1.Manager";
    /// Emitted with a boolean as soon as a shutdown/reboot is scheduled, and
    /// again with `false` if it is cancelled.
    const SIGNAL: &str = "PrepareForShutdown";

    /// Spawn the listener thread.  It lives as long as the process: it blocks on
    /// the signal stream and touches nothing else.
    pub fn spawn() {
        let spawned = thread::Builder::new()
            .name("holaf-ui-session".to_string())
            .spawn(listen);
        if let Err(err) = spawned {
            log::warn!("session: cannot start the logind listener: {err}");
        }
    }

    fn listen() {
        // A machine without a system bus (a container, a CI runner) simply has no
        // logind to ask: the gesture heuristic covers that case.
        let connection = match zbus::blocking::Connection::system() {
            Ok(connection) => connection,
            Err(err) => {
                log::debug!("session: no system bus ({err}) - no logind listener");
                return;
            }
        };
        let proxy = match zbus::blocking::Proxy::new(&connection, DESTINATION, PATH, INTERFACE) {
            Ok(proxy) => proxy,
            Err(err) => {
                log::debug!("session: cannot build the logind proxy: {err}");
                return;
            }
        };
        let signals = match proxy.receive_signal(SIGNAL) {
            Ok(signals) => signals,
            Err(err) => {
                log::debug!("session: cannot subscribe to {INTERFACE}.{SIGNAL}: {err}");
                return;
            }
        };
        for message in signals {
            // A body we cannot read is treated as "yes": a machine shutting down
            // is the case that must win.
            let preparing = message
                .body()
                .deserialize::<bool>()
                .unwrap_or(true);
            set_system_shutdown(preparing);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule itself: only a *recent* gesture keeps the close-to-tray
    /// behaviour, and a shutdown logind told us about always quits.
    #[test]
    fn a_close_with_no_recent_gesture_is_a_session_close() {
        // The X button: the click is a gesture from "now" → hide (the policy is
        // in `tray::close_action_for`).
        assert!(!close_without_gesture(Duration::ZERO, false));
        assert!(!close_without_gesture(
            USER_IDLE_WINDOW - Duration::from_millis(1),
            false
        ));
        // Nobody touched this window for a while → the compositor asked, not a
        // click → quit.
        assert!(close_without_gesture(USER_IDLE_WINDOW, false));
        assert!(close_without_gesture(Duration::from_secs(3600), false));
        // logind wins, whatever the gestures say.
        assert!(close_without_gesture(Duration::ZERO, true));
    }

    /// `install` must survive a machine with no system bus (this container, a CI
    /// runner): it is a `debug` line, never a panic and never a block.
    ///
    /// The process-wide flag [`super::SYSTEM_SHUTDOWN`] is deliberately left
    /// alone here: the other tests read it (through
    /// `AppState::close_action`), and a unit test that flips a global for a
    /// microsecond would make them flaky.  The live proof is
    /// `tests/engine_live.rs::no_pw_cat_after_quit` and the manual bench run.
    #[test]
    fn the_listener_install_never_fails_without_a_system_bus() {
        install();
        install(); // idempotent enough to be called twice
        // The flag is untouched until logind says something.
        assert!(!system_shutdown());
    }
}
