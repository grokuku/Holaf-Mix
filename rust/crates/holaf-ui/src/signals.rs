//! `SIGTERM` / `SIGINT` / `SIGHUP` → a **clean and bounded** exit.
//!
//! # Why this module exists
//!
//! `holaf-ui` had no signal handler at all.  A logout, a `systemctl --user stop`
//! or the end of a session ends with `SIGTERM`, whose default disposition kills
//! the process on the spot: `on_exit` → [`crate::app::AppState::shutdown`] never
//! ran, so the meter `pw-cat` children and the `holafd --fx-host` child were
//! left behind (see the user report: *« quand j'éteins mon ordi, Holaf-Mix ne se
//! coupe pas et bloque l'extinction »*) and the config was never flushed.
//!
//! `holafd` has had this handler for a while (`install_signal_handlers`,
//! `signal_hook` + a thread that iterates the signals); the UI now has the same
//! one, with two differences that matter for a desktop session:
//!
//! * the **first** signal asks the app to leave the ordinary way — it sets
//!   [`quit_requested`], wakes the UI thread (`Context::request_repaint`) and
//!   asks the viewport to close (`ViewportCommand::Close`).  The shell turns
//!   that into `self.quitting = true`, so the close request is **not** answered
//!   with "hide to the tray" (`main.rs::intercept_close`) and the window really
//!   closes → `on_exit` → `shutdown()`, bounded to under 2 s
//!   (`bridge.rs::ENGINE_STOP_TIMEOUT` and friends);
//! * a **second** signal — or, after the first one, the [`WATCHDOG`] expiring —
//!   ends the process with `128 + signal` (the shell convention for "killed by
//!   this signal").  A wedged UI must never hold the machine's shutdown: systemd
//!   would otherwise only kill it after `DefaultTimeoutStopSec` (90 s).

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use egui::ViewportCommand;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

/// How long the app gets to leave on its own after the first signal before the
/// handler ends the process itself.
///
/// Longer than the whole `AppState::shutdown` budget (≤ 2 s: the engine thread
/// join, the FX host stop and the capture children all have their own
/// timeouts) so it never fires on a healthy exit, and far shorter than systemd's
/// 90 s stop timeout so the session is never held by this app.
pub const WATCHDOG: Duration = Duration::from_secs(3);

/// Set by the first signal (and read by the shell every frame).
static QUIT: AtomicBool = AtomicBool::new(false);

/// `install` is idempotent: a second call must not register a second handler
/// (two threads iterating the same signal would read "first" and "second"
/// signal out of one delivery and exit on the spot).
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Has a signal asked the app to leave?
///
/// Polled once per frame by the shell (`HolafApp::handle_signal_quit`).
pub fn quit_requested() -> bool {
    QUIT.load(Ordering::SeqCst)
}

/// The name of a signal this module handles (for the log line).
fn signal_name(signal: i32) -> &'static str {
    match signal {
        SIGTERM => "SIGTERM",
        SIGINT => "SIGINT",
        SIGHUP => "SIGHUP",
        _ => "signal",
    }
}

/// Arm the handlers on `SIGTERM`, `SIGINT` and `SIGHUP`.
///
/// `ctx` is the shell's `egui::Context`: the handler thread runs **outside** the
/// UI thread, so it may only touch what is thread-safe and non-blocking — both
/// `Context::request_repaint` and `Context::send_viewport_cmd` are.  It never
/// touches the app state (which the UI thread owns).
///
/// Returns an error when the signals cannot be registered at all; the caller
/// logs it and runs on (the app then keeps the default disposition, exactly as
/// before this module existed).  A second call is a no-op.
pub fn install(ctx: &egui::Context) -> io::Result<()> {
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let mut signals = match Signals::new([SIGTERM, SIGINT, SIGHUP]) {
        Ok(signals) => signals,
        Err(err) => {
            INSTALLED.store(false, Ordering::SeqCst);
            return Err(err);
        }
    };
    let ctx = ctx.clone();
    thread::Builder::new()
        .name("holaf-ui-signals".to_string())
        .spawn(move || {
            for signal in signals.forever() {
                let name = signal_name(signal);
                if QUIT.swap(true, Ordering::SeqCst) {
                    log::warn!("signal: second {name} - exiting immediately");
                    std::process::exit(128 + signal);
                }
                log::info!("signal: {name} received - quitting");
                // 1. Wake the UI thread: it is parked on the event loop and only
                //    reads `quit_requested()` once per frame.
                ctx.request_repaint();
                // 2. Ask the viewport to close.  When the close request comes
                //    back, `quit_requested()` is true, so `intercept_close`
                //    answers Quit instead of hiding to the tray.
                ctx.send_viewport_cmd(ViewportCommand::Close);
                // 3. A UI that is wedged (a blocked engine call, a dead
                //    compositor) would otherwise never leave.
                spawn_watchdog(signal);
            }
        })
        .map(|_| ())
}

/// End the process if the app is still there [`WATCHDOG`] after the signal.
fn spawn_watchdog(signal: i32) {
    let watchdog = thread::Builder::new()
        .name("holaf-ui-signal-watchdog".to_string())
        .spawn(move || {
            thread::sleep(WATCHDOG);
            log::error!(
                "signal: still running {} ms after - exiting anyway",
                WATCHDOG.as_millis()
            );
            std::process::exit(128 + signal);
        });
    if let Err(err) = watchdog {
        log::warn!("signal: cannot start the exit watchdog: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use signal_hook::low_level::raise;
    use std::process::{Child, Command, Stdio};
    use std::time::Instant;

    /// Environment marker of the re-executed child, and *which* scenario it
    /// plays.  A test that raised a signal inside the test process would work
    /// once and then be ended by [`WATCHDOG`] three seconds later (taking the
    /// whole test binary with it, exit code 143), so every signal is raised in
    /// a child that re-executes the very same test.
    const MARKER: &str = "HOLAF_UI_SIGNAL_CHILD";

    /// The scenario this process plays, when it is a child (`None` in the test
    /// process itself).
    fn child_mode() -> Option<String> {
        std::env::var(MARKER).ok()
    }

    /// Re-execute this test binary running exactly `test`, playing `mode`.
    fn spawn_child(test: &str, mode: &str) -> Child {
        let exe = std::env::current_exe().expect("current exe");
        Command::new(exe)
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(MARKER, mode)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the child test process")
    }

    /// `SIGTERM` must reach the app in a few milliseconds — the session gives
    /// it a second or two at most.
    ///
    /// The child installs the handlers, raises `SIGTERM` and reports whether
    /// [`quit_requested`] flipped within 200 ms (`0` = yes).
    #[test]
    fn sigterm_asks_the_app_to_quit_within_200ms() {
        const NAME: &str = "signals::tests::sigterm_asks_the_app_to_quit_within_200ms";
        if child_mode().as_deref() == Some("fast") {
            let ctx = crate::test_support::headless_context();
            install(&ctx).expect("the signal handlers must install");
            assert!(!quit_requested(), "nothing asked us to leave yet");

            let started = Instant::now();
            raise(SIGTERM).expect("raise SIGTERM");
            while started.elapsed() < Duration::from_millis(200) {
                if quit_requested() {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            if !quit_requested() {
                // Let the harness print its failure and keep the code distinct
                // from the watchdog's 143.
                eprintln!("SIGTERM not seen within 200 ms");
                std::process::exit(9);
            }
            // `install` again is a no-op: a second handler thread would read the
            // *same* delivery as a second signal and exit the process.
            install(&ctx).expect("a second install is a no-op");
            if !quit_requested() {
                std::process::exit(10);
            }
            std::process::exit(0);
        }

        let started = Instant::now();
        let status = spawn_child(NAME, "fast").wait().expect("wait for the child");
        assert_eq!(
            status.code(),
            Some(0),
            "SIGTERM must be seen within 200 ms (child {status:?} after {:?})",
            started.elapsed()
        );
        assert!(
            started.elapsed() < WATCHDOG,
            "the child took {:?}: that is the watchdog, not the handler",
            started.elapsed()
        );
    }

    /// The second signal is the hard stop: `exit(128 + SIGTERM)`, **without**
    /// waiting for the watchdog (which is [`WATCHDOG`] away).
    ///
    /// `std::process::exit` ends the whole test process, so the test re-executes
    /// its own binary: the child installs the handlers, raises `SIGTERM`
    /// twice and must be gone with 143 before the watchdog could have fired.
    #[test]
    fn a_second_signal_exits_hard() {
        const NAME: &str = "signals::tests::a_second_signal_exits_hard";
        if child_mode().as_deref() == Some("hard") {
            let ctx = crate::test_support::headless_context();
            install(&ctx).expect("the signal handlers must install in the child");
            raise(SIGTERM).expect("first SIGTERM");
            let started = Instant::now();
            while !quit_requested() && started.elapsed() < Duration::from_secs(1) {
                thread::sleep(Duration::from_millis(2));
            }
            assert!(quit_requested(), "the child saw the first signal");
            raise(SIGTERM).expect("second SIGTERM");
            // Only the second signal (or the watchdog, 3 s later) can end the
            // process here; a code of 9 below means neither did.
            thread::sleep(Duration::from_secs(2));
            std::process::exit(9);
        }

        let started = Instant::now();
        let status = spawn_child(NAME, "hard").wait().expect("wait for the child");
        let elapsed = started.elapsed();
        assert_eq!(
            status.code(),
            Some(143),
            "a second SIGTERM must end the process with 128+15 (got {status:?} after {elapsed:?})"
        );
        assert!(
            elapsed < WATCHDOG,
            "the child took {elapsed:?}: that is the watchdog, not the second signal"
        );
    }
}
