//! `holaf-ui` — the desktop app (eframe + glow).
//!
//! Everything of interest lives in the library: this file parses the CLI, loads
//! the real `config.json` ([`AppState::from_config`]), attaches the engine and
//! wires the `eframe::App` shell to `holaf_ui::render` — the exact same call the
//! headless snapshot binary makes.  Keeping this thin is deliberate: a UI that
//! can only be looked at through a GPU window is a UI that cannot be tested.
//!
//! # Running
//!
//! ```text
//! cargo run -p holaf-ui                                # with the PipeWire engine + MIDI
//! cargo run -p holaf-ui -- --config /tmp/test.json     # a specific config
//! cargo run -p holaf-ui -- --midi-list                 # which controllers are visible
//! cargo run -p holaf-ui --no-default-features          # UI only, no engine, no MIDI
//! ```
//!
//! On a machine with no display server this exits with a clear error instead of
//! a panic (see `docs/ui-rust-design.md` §"Capture").
//!
//! # Why the MIDI device lives here
//!
//! The library (`holaf_ui`) owns the *policy* — which CC drives what, learn,
//! reconnection timing — in pure, always-compiled, always-tested code
//! (`holaf_ui::midi`).  Opening an ALSA port needs `midir` and a sequencer, so it
//! happens in this shell, in [`MidiDevice`]: open, retry every
//! [`RETRY_INTERVAL`](holaf_ui::midi::RETRY_INTERVAL), notice an unplugged
//! controller, and hand the messages to `AppState::handle_midi_message` like any
//! other user gesture.

use std::path::PathBuf;
use std::process::ExitCode;

use eframe::egui;
use holaf_ui::app::AppState;

/// The eframe shell: an [`AppState`] plus a frame counter used for logging.
struct HolafApp {
    state: AppState,
    frames: u64,
    /// Whether the window is currently shown.  The tray's Show/Hide entry toggles
    /// it; egui hides/shows the viewport with `ViewportCommand::Visible`.
    window_visible: bool,
    /// Set by the tray's Quit (or anything else that means "really leave"):
    /// the close request that follows must **not** be turned into a hide.
    ///
    /// This is what made "Quit" from the tray do nothing: it asked the window to
    /// close, the close request came back on the next frame, `close_action()`
    /// answered `Hide` (a tray exists and the preference is on) and the app went
    /// back to the tray instead of quitting.
    quitting: bool,
    /// When the user last did something **in this window** (mouse, keyboard,
    /// tray menu, MIDI controller).
    ///
    /// It tells a click on the X button from the close request a logout sends
    /// ([`holaf_ui::session`]): a click is a gesture from *now* (so the window
    /// goes to the tray, the wanted behaviour), a compositor-issued close at
    /// logout arrives long after the last gesture (so the app quits instead of
    /// holding the machine's shutdown).
    last_gesture: std::time::Instant,
    /// The MIDI controller this window drives (`--features midi` only).
    #[cfg(feature = "midi")]
    midi: MidiDevice,
}

/// Command line of the desktop app (deliberately tiny: the config path is the
/// only thing a user or a test harness needs to vary).
#[derive(Debug, Clone, Default, PartialEq)]
struct Args {
    /// `--config <path>`; `None` = [`holaf_core::config::default_config_path`].
    config: Option<PathBuf>,
    /// `--midi <port name>`: the MIDI input to listen to (`--features midi`).
    midi_port: Option<String>,
    /// `--midi-list`: print the MIDI inputs and exit.
    midi_list: bool,
    /// `--no-always-on-top` / `--always-on-top`: override the stored flag.
    always_on_top: Option<bool>,
}

fn parse_args(argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args::default();
    let mut argv = argv.peekable();
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "--config" | "-c" => {
                let value = argv.next().ok_or_else(|| format!("{arg} needs a path"))?;
                args.config = Some(PathBuf::from(value));
            }
            "--midi" => {
                let value = argv
                    .next()
                    .ok_or_else(|| format!("{arg} needs a port name"))?;
                args.midi_port = Some(value.to_string());
            }
            "--midi-list" => args.midi_list = true,
            "--always-on-top" => args.always_on_top = Some(true),
            "--no-always-on-top" => args.always_on_top = Some(false),
            "--help" | "-h" => {
                return Err(
                    "usage: holaf-ui [--config FILE.json] [--midi PORT] [--midi-list]\n\
                     [--always-on-top | --no-always-on-top]\n\n\
                     Loads the given config.json (default: the repo's config.json) \
                     and drives the PipeWire engine.  The MIDI controller stored in \
                     ui_rust.midi_port is opened automatically (a MIDI Mix is picked \
                     by name on first run); --midi PORT overrides it for one run and \
                     --midi-list prints the port names to choose from.  The port can \
                     also be changed at run time: window menu > MIDI port..."
                        .to_string(),
                )
            }
            other => return Err(format!("unknown argument {other:?} (try --help)")),
        }
    }
    Ok(args)
}

impl HolafApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        state: AppState,
        #[cfg(feature = "midi")] midi: MidiDevice,
    ) -> Self {
        // The theme owns every colour the UI uses; egui's own style only
        // matters for the dialogs.
        cc.egui_ctx.set_visuals(egui::Visuals::dark());

        // Starting geometry.  Width: exactly what the strip count requires
        // (Qt's `setFixedWidth(Σ section_width)`), pinned by the size hints so a
        // horizontal drag cannot move it (`layout::size_hints`; re-asserted every
        // frame by `layout::enforce_window_width`).  Height: the one saved in
        // `config.json` (`window.height`), else the theme's, free for the user to
        // drag from then on.
        let theme = &state.theme.theme;
        let (_, outputs) = holaf_ui::layout::counts(&state.strips);
        let (min_size, max_size) = holaf_ui::layout::size_hints(
            holaf_ui::layout::required_width_for(&state.strips),
            holaf_ui::layout::minimum_window_height(theme, outputs),
        );
        cc.egui_ctx
            .send_viewport_cmd(egui::ViewportCommand::MinInnerSize(min_size));
        cc.egui_ctx
            .send_viewport_cmd(egui::ViewportCommand::MaxInnerSize(max_size));
        let height = state
            .geometry()
            .map(|geometry| geometry.height.max(200.0))
            .unwrap_or(theme.dimensions.window_height);
        cc.egui_ctx
            .send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                holaf_ui::layout::required_width_for(&state.strips) as f32,
                height,
            )));

        log::info!(
            "ui: {} strips, theme {:?}, engine {:?}",
            state.strips.len(),
            state.theme.name,
            state.engine
        );
        // `SIGTERM`/`SIGINT`/`SIGHUP` → the same clean exit the tray's Quit entry
        // runs (see `holaf_ui::signals`).  Installed as early as possible (the
        // engine thread is already running) so a `kill` during start-up is
        // honoured too; a failure is a warning, never a reason to refuse to run.
        if let Err(err) = holaf_ui::signals::install(&cc.egui_ctx) {
            log::warn!("ui: cannot install the signal handlers: {err}");
        }
        Self {
            state,
            frames: 0,
            window_visible: true,
            quitting: false,
            last_gesture: std::time::Instant::now(),
            #[cfg(feature = "midi")]
            midi,
        }
    }
}

impl eframe::App for HolafApp {
    /// Close button: quit, unless a tray icon is available *and* the user asked
    /// for hide-on-close (Qt's `closeEvent` rule, see [`holaf_ui::tray`]).
    ///
    /// Whether closing hides or quits is decided in [`Self::intercept_close`]
    /// by `tray::available()`: with no tray icon (no StatusNotifier host, or a
    /// build without the `tray` feature) the close is allowed and the app
    /// exits — hiding it would leave an unreachable process.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Shutdown mirrors `make_shutdown_all`: pending config write, engine
        // `Shutdown`, join — no PipeWire object or capture child survives.
        self.state.shutdown();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frames += 1;
        if self.frames == 1 {
            log::info!(
                "first frame: {} strips, theme {:?}",
                self.state.strips.len(),
                self.state.theme.name
            );
        }
        // A gesture in this window is what makes a close request "the user
        // closed the window" rather than "the session is ending".
        if ui.ctx().input(|input| !input.events.is_empty()) {
            self.last_gesture = std::time::Instant::now();
        }
        // A signal comes **before** the close request it causes: setting
        // `quitting` here is what keeps `intercept_close` from answering it with
        // "hide to the tray".
        self.handle_signal_quit(ui.ctx());
        // The close button: hide (and stay alive in the tray) only when a tray
        // icon is actually there; otherwise let the window close and the app exit
        // (`on_exit` → `shutdown`).  This is the Qt `closeEvent` rule.
        self.intercept_close(ui.ctx());
        self.pump_midi(ui.ctx());
        self.pump_tray(ui.ctx());
        holaf_ui::render(&mut self.state, ui);
    }
}

impl HolafApp {
    /// Turn a WM close request into the [`holaf_ui::tray::CloseAction`]: with a
    /// tray + the preference, the window is hidden (`CancelClose` + `Visible`
    /// false + `Minimized`) and the app keeps running in the tray; otherwise the
    /// close is allowed and eframe runs `on_exit`/`shutdown`.
    ///
    /// The preference defaults to **hide** (the Qt `closeEvent`): “la croix
    /// quitte complètement le programme, moi je pensais que ça allait juste
    /// fermer la fenêtre pour ne laisser que le tray icon”.  The fallback is the
    /// safety net and is checked first by [`holaf_ui::tray::close_action`]: no
    /// real tray icon (no StatusNotifier host) → **quit**, never hide a window
    /// nobody could bring back.
    fn intercept_close(&mut self, ctx: &egui::Context) {
        let requested = ctx.input(|input| input.viewport().close_requested());
        if !requested {
            return;
        }
        // Is this close the *session* leaving?  The compositor's
        // `xdg_toplevel.close` at logout is the very same event as a click on the
        // X (`holaf_ui::session`), and answering it with "hide to the tray" is
        // what made the machine wait for its timeout at every shutdown.
        let session_ending = holaf_ui::session::close_without_gesture(
            self.last_gesture.elapsed(),
            holaf_ui::session::system_shutdown(),
        );
        // `quitting` is the tray's Quit entry (or a signal): it always means
        // "quit", even when closing the window would only hide it
        // (`close_action_with_session`).
        match self
            .state
            .close_action_with_session(self.quitting, session_ending)
        {
            holaf_ui::tray::CloseAction::Hide => {
                log::info!("ui: close requested - hiding to the tray");
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                // `Visible(false)` alone is a no-op on Wayland; `send_visible`
                // sends `Minimized` too, which both backends honour.
                send_visible(ctx, false);
                self.window_visible = false;
            }
            holaf_ui::tray::CloseAction::Quit => {
                log::info!(
                    "ui: close requested - quitting ({})",
                    if self.quitting {
                        "tray Quit or signal"
                    } else if session_ending {
                        "the session is ending"
                    } else if holaf_ui::tray::available() {
                        "ui_rust.tray_hide_on_close is off"
                    } else {
                        "no tray icon available"
                    }
                );
            }
        }
    }

    /// A signal (`SIGTERM`/`SIGINT`/`SIGHUP`) means "leave now" — the same thing
    /// the tray's Quit entry means, so it is handled the same way: the close
    /// request that follows must not be turned into "hide to the tray", and the
    /// wait for it must not be open-ended (a wedged engine must not hold the
    /// machine's shutdown).
    fn handle_signal_quit(&mut self, ctx: &egui::Context) {
        if self.quitting || !holaf_ui::signals::quit_requested() {
            return;
        }
        log::info!("signal: quitting");
        self.quitting = true;
        // The signal thread already asked the viewport to close; sending it
        // again here is harmless and covers the case where the first one was
        // consumed by a frame that ran before `quitting` was set.
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Dispatch the system tray's events (feature `tray`; a no-op otherwise).
    ///
    /// Polled once per frame from the UI thread — `muda`'s channel is `Send`, so
    /// this reads the menu clicks without touching GTK.  Each [`TrayEvent`] maps
    /// onto exactly what the equivalent window control does (context-menu
    /// "Restart audio engine", the close button, show/hide).
    fn pump_tray(&mut self, ctx: &egui::Context) {
        for event in holaf_ui::tray::poll() {
            // A tray click is the user, in this app: it resets the "is this a
            // session close?" clock like any other gesture.
            self.last_gesture = std::time::Instant::now();
            match event {
                holaf_ui::tray::TrayEvent::ToggleWindow => {
                    self.window_visible = !self.window_visible;
                    log::info!(
                        "tray: {}",
                        if self.window_visible { "show window" } else { "hide window" }
                    );
                    send_visible(ctx, self.window_visible);
                }
                holaf_ui::tray::TrayEvent::RestartEngine => {
                    log::info!("tray: restart audio engine");
                    self.state.restart_engine(std::time::Instant::now());
                }
                // The three entries below opened the window's right-click menu
                // until it was removed (user request): they are application
                // *actions*, so they reach the very same `UiAction`s and their
                // dialogs.  The window is un-hidden first — a dialog opening
                // behind a hidden window would look like nothing happened.
                holaf_ui::tray::TrayEvent::OpenDiagnostics => {
                    log::info!("tray: debug window");
                    self.show_window(ctx);
                    self.state.apply(holaf_ui::app::UiAction::OpenDiagnostics);
                }
                holaf_ui::tray::TrayEvent::OpenProjectPage => {
                    log::info!("tray: open project page");
                    self.state.apply(holaf_ui::app::UiAction::OpenProjectPage);
                }
                holaf_ui::tray::TrayEvent::MidiPortPicker => {
                    log::info!("tray: MIDI port picker");
                    self.show_window(ctx);
                    self.state
                        .apply(holaf_ui::app::UiAction::OpenMidiPortPicker);
                }
                holaf_ui::tray::TrayEvent::Quit => {
                    log::info!("tray: quit");
                    // `ViewportCommand::Close` runs the normal exit path
                    // (`on_exit` → `AppState::shutdown`): no PipeWire object or
                    // capture child survives.  The `quitting` flag is what keeps
                    // `intercept_close` from turning this close request back into
                    // "hide to the tray" — the bug that made the Quit entry do
                    // nothing at all.
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    /// Bring the window back before an action that needs it (a dialog, a
    /// picker).  No-op when it is already up.
    fn show_window(&mut self, ctx: &egui::Context) {
        if self.window_visible {
            return;
        }
        self.window_visible = true;
        send_visible(ctx, true);
        ctx.request_repaint();
    }

    /// Move messages between the controller and the model (`--features midi`).
    /// The port lives in [`MidiDevice`], not in `AppState`: the UI library stays
    /// free of ALSA (its MIDI policy is pure), and the shell is the only place
    /// that touches a device.  A closed/disappeared port is a status line, never
    /// a crash.
    fn pump_midi(&mut self, #[allow(unused_variables)] ctx: &egui::Context) {
        #[cfg(feature = "midi")]
        {
            // Hand the context to the reader thread the first time (the port may
            // be opened later, at any point of the session).
            if self.midi.ctx.is_none() {
                self.midi.ctx = Some(ctx.clone());
            }
            if self.midi.pump(&mut self.state, std::time::Instant::now()) {
                // A controller message is user input, exactly like a mouse move:
                // repaint **now** instead of waiting for the next 40 ms meter
                // tick, otherwise a knob sweep is drawn in 40 ms steps and feels
                // "saccadé" while the mouse stays smooth.
                self.last_gesture = std::time::Instant::now();
                ctx.request_repaint();
            }
        }
        #[cfg(not(feature = "midi"))]
        {
            // Without the `midi` feature the mappings still load, show and save
            // (they are config data); only the device I/O is missing.  Say so
            // instead of pretending a controller could work.
            if self.state.midi_ports_error.is_none() {
                self.state.midi_ports_error = Some(
                    "this build has no MIDI support (rebuild with the `midi` feature)".to_string(),
                );
            }
            let pending = self.state.take_midi_feedback();
            if !pending.is_empty() {
                log::debug!(
                    "midi: {} LED message(s) dropped (build without --features midi)",
                    pending.len()
                );
            }
        }
    }
}

/// Show or hide the window, on every backend.
///
/// The commands themselves live in [`holaf_ui::tray::visibility_commands`] so the
/// policy is unit-tested without a window: `ViewportCommand::Visible(false)`
/// alone is **not** enough on Wayland (a client cannot unmap its own toplevel
/// there, winit has no protocol for it), so the hide is a *pair* with
/// `Minimized(true)` — the user report “la croix ne ferme plus la fenêtre” was
/// exactly that no-op.  Restoring sends the mirror pair and focuses.
fn send_visible(ctx: &egui::Context, visible: bool) {
    for command in holaf_ui::tray::visibility_commands(visible) {
        ctx.send_viewport_cmd(command);
    }
}

/// How often the port list is re-read after a failure.
///
/// A failure to *list* ports is a static condition (no ALSA sequencer on this
/// machine), not a flapping device: retrying it every 2 s would only spam the
/// console with ALSA's own stderr message.  A port that is merely absent keeps the
/// 2 s retry ([`holaf_ui::midi::RETRY_INTERVAL`]) so plugging the controller back
/// in is picked up at once.
#[cfg(feature = "midi")]
const PROBE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(10);

/// The MIDI controller driver of the app (`--features midi`).
///
/// Everything it *decides* is in [`holaf_ui::midi::MidiRuntime`] (pure, tested);
/// this type only performs the I/O: probe the port list, open, drain, send the
/// LEDs, drop the connection when the device disappears.  It is polled once per
/// frame, so nothing here may block.
#[cfg(feature = "midi")]
struct MidiDevice {
    runtime: holaf_ui::midi::MidiRuntime,
    port: Option<holaf_ui::midi::MidiPort>,
    /// When the port list is read again (presence check + status), `None` = now.
    next_probe: Option<std::time::Instant>,
    /// When the controller's lamps are re-synced with the mixer.
    next_sync: std::time::Instant,
    /// The last port-list failure, so a missing ALSA sequencer is logged once per
    /// change instead of twice a second.
    list_error: Option<String>,
    /// The port list the automatic selection last ran on (see
    /// [`Self::retry_auto_select`]): the probe runs every 2 s, and "no controller
    /// recognised" must not be logged at that rate.
    auto_tried: Option<Vec<String>>,
    /// The last miss the retry loop reported, so the same sentence is not logged
    /// five times a screen.
    last_miss: Option<String>,
    /// The window's `egui::Context`, handed to the MIDI reader thread so a
    /// message can wake the UI at once (`MidiPort::open_with_wake`).  Set on the
    /// first frame: without it, a knob would only be *seen* on the next vumeter
    /// tick (40 ms), which is exactly what made MIDI feel jerky next to the mouse.
    ctx: Option<egui::Context>,
}

#[cfg(feature = "midi")]
impl MidiDevice {
    fn new(desired: Option<String>) -> Self {
        Self {
            runtime: holaf_ui::midi::MidiRuntime::new(desired),
            port: None,
            next_probe: None,
            next_sync: std::time::Instant::now(),
            list_error: None,
            auto_tried: None,
            last_miss: None,
            ctx: None,
        }
    }

    /// One frame of MIDI work: follow the selection, (re)connect, move messages
    /// and LEDs, keep the status line honest.
    ///
    /// Returns `true` when at least one controller message was applied this
    /// frame: the shell then asks for an immediate repaint, so a knob sweep is
    /// drawn as fast as the controller sends it instead of once per meter tick.
    fn pump(&mut self, state: &mut AppState, now: std::time::Instant) -> bool {
        // 1. The user may have picked another port (menu, picker, --midi).
        self.follow_selection(state, "controller changed");

        // 2. Probe the ports: the picker's list, and the answer to "is my
        //    controller still there?".
        let probed = self.probe(state, now);
        if let Some(port) = &self.port {
            // Deliberately the **exact** name: the open connection is bound to one
            // ALSA client, so a controller re-announced under a new client id is a
            // dead connection — step 3 then resolves the identity to today's name
            // and opens it again.
            let name = port.name().to_string();
            if !holaf_ui::midi::port_present(&state.midi_ports, &name) {
                log::warn!("midi: controller {name:?} disappeared - looking for it again");
                self.close(state, &format!("{name} disconnected"));
            }
        }

        // 3. (Re)open what is due.  A failed *list* means no sequencer at all:
        //    opening would fail the same way, so the attempt is skipped and the
        //    status line carries the reason.
        if probed {
            // The boot race: `/dev/snd/seq` is not always ready when the window
            // opens (the startup listing then sees nothing), and a controller
            // plugged in later must still be picked up in the *same* session.
            if state.midi_port_auto && state.midi_port_request.is_none() {
                self.retry_auto_select(state);
            }
            // `attempt` resolves the wanted identity against the list it was just
            // handed: a controller that came back under another ALSA client id is
            // found again, and a name that no longer exists is never re-opened.
            match self.runtime.attempt(&state.midi_ports, now) {
                holaf_ui::midi::PortAttempt::Open(name) => self.open(state, &name),
                holaf_ui::midi::PortAttempt::Nothing => {}
                holaf_ui::midi::PortAttempt::Missed(_) => self.report_miss(state),
            }
        }

        // 4. Messages in, LEDs out.
        let handled = self.drain_events(state, now);
        if self.port.is_some() && now >= self.next_sync {
            self.next_sync = now + std::time::Duration::from_secs(1);
            // A mute toggled from the mouse, a strip added, a label changed: the
            // controller's lamps must follow the mixer, not the last MIDI event.
            state.restore_midi_button_states();
        }
        let feedback = state.take_midi_feedback();
        match &self.port {
            Some(port) => {
                for message in feedback {
                    port.send(message);
                }
            }
            None => {
                if !feedback.is_empty() {
                    log::debug!(
                        "midi: {} LED message(s) dropped (no controller)",
                        feedback.len()
                    );
                }
            }
        }
        handled
    }

    /// Read the port list; returns whether it could be read.
    fn probe(&mut self, state: &mut AppState, now: std::time::Instant) -> bool {
        if self.next_probe.is_some_and(|at| now < at) {
            return self.list_error.is_none() && state.midi_ports_error.is_none();
        }
        self.next_probe = Some(now + holaf_ui::midi::RETRY_INTERVAL);
        match holaf_ui::midi::MidiPort::ports() {
            Ok(ports) => {
                state.midi_ports = ports.inputs;
                state.midi_ports_error = None;
                if self.list_error.take().is_some() {
                    log::info!("midi: the MIDI port list is readable again");
                }
                true
            }
            Err(err) => {
                state.midi_ports.clear();
                state.midi_ports_error = Some(err.clone());
                if self.list_error.as_deref() != Some(err.as_str()) {
                    log::warn!("midi: cannot list the MIDI ports: {err}");
                    self.list_error = Some(err.clone());
                }
                // Static failure (no sequencer): do not hammer it.
                self.next_probe = Some(now + PROBE_BACKOFF);
                self.runtime.on_failed(err);
                state.midi_connected = false;
                self.publish_status(state);
                false
            }
        }
    }

    /// Follow what the UI wants (menu, picker, `--midi`, automatic pick) into the
    /// runtime; a change drops the open connection at once, so the next probe opens
    /// the new one.
    fn follow_selection(&mut self, state: &mut AppState, reason: &str) {
        if self.runtime.set_desired(state.midi_port_request.clone()) {
            self.close(state, reason);
            self.next_probe = None;
        }
    }

    /// Run the automatic selection again when the port list changed.
    ///
    /// `main` runs it once before the window opens, which is a race: `/dev/snd/seq`
    /// is often not ready yet, the list is empty, and without this retry the
    /// controller would stay silent for the whole session.  `midi_port_auto` is the
    /// guard that keeps an explicit choice (including "No controller", `null`) out
    /// of it; the list comparison keeps the "none recognised" line from being logged
    /// every 2 s.
    fn retry_auto_select(&mut self, state: &mut AppState) {
        if state.midi_ports.is_empty() {
            self.auto_tried = None;
            return;
        }
        if self.auto_tried.as_ref() == Some(&state.midi_ports) {
            return;
        }
        self.auto_tried = Some(state.midi_ports.clone());
        if auto_select_midi_port(state) {
            self.follow_selection(state, "controller adopted");
        }
    }

    fn open(&mut self, state: &mut AppState, name: &str) {
        match holaf_ui::midi::MidiPort::open_with_wake(name, self.ctx.clone()) {
            Ok(port) => {
                log::info!("midi: listening on {name:?}");
                self.port = Some(port);
                self.runtime.on_opened(name);
                state.midi_port_name = Some(name.to_string());
                state.midi_connected = true;
                self.last_miss = None;
                self.publish_status(state);
                // The lamps must match the mixer at once (`_sync_initial_midi_leds`,
                // which Qt delayed by 200 ms because some controllers drop the
                // very first messages).
                self.next_sync = std::time::Instant::now();
            }
            Err(err) => {
                log::warn!("midi: cannot open {name:?}: {err}");
                self.runtime.on_failed(err);
                state.midi_connected = false;
                self.publish_status(state);
            }
        }
    }

    fn close(&mut self, state: &mut AppState, reason: &str) {
        // Only a port that was *open* counts as lost: dropping a selection (or
        // switching to another one) must not read as "your controller failed".
        if self.port.take().is_some() {
            self.runtime.on_lost(reason);
        }
        state.midi_connected = false;
        state.midi_port_name = None;
        self.publish_status(state);
    }

    /// Put the runtime's one-line verdict in the status notice (nothing when it has
    /// nothing to say).
    fn publish_status(&mut self, state: &mut AppState) {
        if let Some(line) = self.runtime.status_line() {
            state.status = Some(line);
        }
    }

    /// Nothing could be opened: say *why*, once per change (the lookup repeats every
    /// 2 s and would otherwise fill the log with the same sentence).
    fn report_miss(&mut self, state: &mut AppState) {
        let Some(line) = self.runtime.status_line() else {
            return;
        };
        if self.last_miss.as_deref() != Some(line.as_str()) {
            log::warn!("midi: {line}");
            self.last_miss = Some(line.clone());
        }
        state.status = Some(line);
    }

    /// Apply everything the controller has queued.  Returns how many messages
    /// were handled (the shell repaints at once when it is not zero).
    ///
    /// The port's reader thread fills a channel as the messages arrive, so this
    /// drain is the only latency between the knob and the fader — there is no
    /// throttle left in the path (`midi::decode` applies every message, the
    /// engine side coalesces to 25 Hz with last-value-wins).
    fn drain_events(&mut self, state: &mut AppState, now: std::time::Instant) -> bool {
        let Some(port) = &self.port else { return false };
        let mut handled = false;
        for event in port.drain() {
            match event {
                holaf_ui::midi::MidiEvent::Message(message) => {
                    state.handle_midi_message(message, now);
                    handled = true;
                }
                holaf_ui::midi::MidiEvent::Opened(name) => {
                    log::info!("midi: port {name:?} opened");
                }
                holaf_ui::midi::MidiEvent::Error(reason) => {
                    log::warn!("midi: {reason}");
                    self.close(state, &reason);
                    return handled;
                }
            }
        }
        handled
    }
}

/// List the MIDI ports the system offers, at startup.
///
/// This is the single most useful thing the log can say for a controller that
/// does not answer: the exact names `--midi` and the port picker expect (with
/// several devices, "MIDI Mix MIDI 1" and "Midi Through Port-0" are otherwise
/// indistinguishable from a typo).  Each name is printed with its **identity**
/// when they differ — the part that survives a reboot, and what the config stores.
#[cfg(feature = "midi")]
fn log_midi_ports(state: &mut AppState) {
    match holaf_ui::midi::MidiPort::ports() {
        Ok(ports) => {
            state.midi_ports = ports.inputs.clone();
            state.midi_ports_error = None;
            if ports.inputs.is_empty() {
                log::info!("midi: no MIDI input found (plug the controller in, see --midi-list)");
            } else {
                log::info!("midi: {} input port(s):", ports.inputs.len());
                for name in &ports.inputs {
                    log::info!("midi:   in  {}", describe_port(name));
                }
            }
            for name in &ports.outputs {
                log::info!("midi:   out {} (LED feedback)", describe_port(name));
            }
        }
        Err(err) => {
            state.midi_ports_error = Some(err.clone());
            log::warn!("midi: cannot list the MIDI ports: {err}");
            // Said once, in the status bar: a build/box without an ALSA
            // sequencer is a fact the user should see, not only read in a log.
            state.status = Some(format!("MIDI unavailable: {err}"));
        }
    }
}

/// A port name for a human: the raw ALSA name, plus its identity when the two
/// differ (`"MIDI Mix:MIDI Mix MIDI 1 24:0" (identity "MIDI Mix:MIDI Mix MIDI 1")`).
///
/// The identity is what `ui_rust.midi_port` stores and what a `--midi` argument may
/// use, so printing only the full name left the user unable to recognise it.
#[cfg(feature = "midi")]
fn describe_port(name: &str) -> String {
    let identity = holaf_ui::midi::port_identity(name);
    match &identity.ids {
        Some(_) => format!("{name} (identity {:?})", identity.identity),
        None => name.to_string(),
    }
}

/// Pick a controller when the config does not name one.
///
/// `ui_rust.midi_port` absent = never chosen: recognise the MIDI Mix (or the only
/// port there is) and store it, so the next start connects straight to it.  The Qt
/// UI re-picked a port at every start (`_init_midi`: first name containing "mix",
/// else the first port); here the choice is remembered, and an *explicit* "no
/// controller" is never overridden.
///
/// Called once before the window opens **and** again by the shell whenever the port
/// list changes ([`MidiDevice::retry_auto_select`]), because the first call races
/// with `/dev/snd/seq`.  Returns whether a controller was adopted.
#[cfg(feature = "midi")]
fn auto_select_midi_port(state: &mut AppState) -> bool {
    if !state.midi_port_auto || state.midi_port_request.is_some() {
        return false;
    }
    let ports = state.midi_ports.clone();
    match holaf_ui::midi::choose_port(&ports, None) {
        Some(name) => {
            // `adopt_midi_port` stores the **identity**, so the auto-selection
            // survives the next reboot like a manual choice.
            log::info!("midi: selected {name:?} automatically (MIDI port menu to change it)");
            state.adopt_midi_port(&name, std::time::Instant::now());
            true
        }
        None if !ports.is_empty() => {
            log::info!(
                "midi: {} controller(s) found, none recognised - pick one in the MIDI port menu",
                ports.len()
            );
            false
        }
        None => false,
    }
}

fn main() -> ExitCode {
    holaf_ui::logbuf::install("info");

    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    #[cfg(feature = "midi")]
    if args.midi_list {
        match holaf_ui::midi::MidiPort::ports() {
            Ok(ports) => {
                if ports.inputs.is_empty() {
                    println!("no MIDI input found");
                } else {
                    println!(
                        "MIDI inputs ({}) - the names --midi accepts (full name, or the identity \
                         in brackets, which survives a reboot):",
                        ports.inputs.len()
                    );
                    for name in &ports.inputs {
                        println!("  {}", describe_port(name));
                    }
                }
                if ports.outputs.is_empty() {
                    println!("no MIDI output found (LED feedback unavailable)");
                } else {
                    println!("MIDI outputs ({}) - LED feedback:", ports.outputs.len());
                    for name in &ports.outputs {
                        println!("  {}", describe_port(name));
                    }
                }
            }
            Err(err) => {
                eprintln!("cannot query the MIDI ports: {err}");
                return ExitCode::FAILURE;
            }
        }
        return ExitCode::SUCCESS;
    }

    let config_path = args
        .config
        .unwrap_or_else(holaf_core::config::default_config_path);
    log::info!("config: {}", config_path.display());

    // Only mutated when a backend is compiled in (see the `cfg` block below).
    #[allow(unused_mut)]
    let mut state = AppState::from_config(&config_path);
    // The flag lives in `config.json` (`ui_rust.always_on_top`, default `true`
    // like the Qt `WindowStaysOnTopHint`); the command line is the override a
    // user needs on a WM that fights it.
    if let Some(value) = args.always_on_top {
        state.always_on_top = value;
    }

    #[cfg(feature = "engine-pw")]
    {
        // The backend connects (and applies the loaded snapshot) on its own
        // thread; a missing daemon becomes a visible banner, never a crash.
        // `ui_rust.mono_downmix` is read once here: the engine thread owns the
        // link policy, so the choice has to travel with its start-up.
        let downmix = state.mono_downmix();
        state.attach_engine(holaf_ui::bridge::EngineBridge::spawn_pipewire(downmix));
        log::info!("engine: PipeWire backend attached");
    }
    #[cfg(not(feature = "engine-pw"))]
    log::info!("engine: no backend compiled in (demo meters), see feature `engine-pw`");

    // Tray policy: with no tray icon the close button must quit (it does), and
    // the "always on top" flag is a *stored preference* here instead of the
    // unconditional `WindowStaysOnTopHint` the Qt build set.
    //
    // The tray itself is behind the `tray` feature (ksni: a D-Bus
    // StatusNotifierItem, no GTK).  `install()` never panics: a missing
    // StatusNotifier host, session bus or display logs a warning and
    // `available()` stays `false`, so closing the window quits — the safe
    // fallback on a bare Wayland session with no tray host.
    holaf_ui::tray::install();
    // Listen for the session's own shutdown signal (logind's
    // `PrepareForShutdown`, feature `tray`): the compositor's close request at a
    // logout is indistinguishable from the X button, and answering it with "hide
    // to the tray" holds the machine's shutdown.  Never blocks, never fails hard
    // — without a system bus the gesture heuristic in `intercept_close` takes
    // over.
    holaf_ui::session::install();
    log::info!(
        "ui: always_on_top={}, tray={}",
        state.always_on_top,
        if holaf_ui::tray::available() {
            "available"
        } else {
            "unavailable"
        }
    );
    // The invariant `close_action` encodes: hide only when a tray exists **and**
    // the user asked for it (`ui_rust.tray_hide_on_close`, default **on** like
    // the Qt `closeEvent`).  A build/time without a tray must quit, never hide an
    // unreachable window — that is the fallback, and it is checked first.
    if !holaf_ui::tray::available() {
        log::info!("ui: closing the window quits (no tray icon compiled/available)");
    } else if state.tray_hide_on_close {
        log::info!(
            "ui: closing the window hides it to the tray (ui_rust.tray_hide_on_close is on)"
        );
    } else {
        log::info!("ui: closing the window quits (ui_rust.tray_hide_on_close is off)");
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Holaf-Mix")
            // Horizontally the window is NOT the user's to size: it is locked to
            // `Σ section_width(strip count)` by `layout::enforce_window_width`
            // (see that function for why a ViewportCommand beats
            // `with_min_inner_size == with_max_inner_size`: the latter is a hint
            // the WM applies *after* the drag, so the window visibly stretches
            // then snaps back — and tiling WMs ignore it outright).  Resizing
            // stays enabled because the *height* is free: the strips stretch.
            //
            // The height floor (`ViewportCommand::MinInnerSize`) is sent from
            // `HolafApp::new`, once the theme is known.
            .with_resizable(true),
        ..Default::default()
    };
    // `run_native` returns an error (rather than panicking) when there is no
    // display server — the case on a headless machine.  Say so usefully instead
    // of dumping a winit error struct at the user.
    //
    // The controller is chosen *before* the window is created: a missing or
    // unplugged one is then a warning in the log and a line in the status bar,
    // never a failed window.
    #[cfg(feature = "midi")]
    let midi = {
        // `--midi PORT` overrides the stored controller for this run (a test
        // harness, a second controller); it is not persisted.  A full name and an
        // identity are both accepted (`resolve_port`).
        if let Some(name) = args.midi_port.clone() {
            log::info!("midi: --midi {name:?} overrides the stored controller");
            state.midi_port_request = Some(name);
            state.midi_port_auto = false;
        }
        log_midi_ports(&mut state);
        auto_select_midi_port(&mut state);
        if let Some(wanted) = &state.midi_port_request {
            // The *identity* is what the retry loop will look for, whatever ids the
            // sequencer hands out: say that, not the raw name it came from.
            let identity = holaf_ui::midi::port_identity(wanted).identity;
            log::info!("midi: will look for the controller with identity {identity:?}");
        }
        MidiDevice::new(state.midi_port_request.clone())
    };

    match eframe::run_native(
        "Holaf-Mix",
        options,
        Box::new(move |cc| {
            Ok(Box::new(HolafApp::new(
                cc,
                state,
                #[cfg(feature = "midi")]
                midi,
            )))
        }),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("holaf-ui: cannot open a window: {err}");
            let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
            let x11 = std::env::var_os("DISPLAY").is_some();
            if !wayland && !x11 {
                eprintln!("holaf-ui: no display server (DISPLAY / WAYLAND_DISPLAY are unset).");
                eprintln!("           To render the UI to a PNG instead:");
                eprintln!(
                    "           cargo run -p holaf-ui --bin holaf-ui-snapshot -- --out /tmp/holaf-ui.png"
                );
            } else if !wayland {
                // This build targets Wayland (see `crates/holaf-ui/Cargo.toml`):
                // there is no X11 backend compiled in, so an X11-only session
                // cannot show it.  Say so, and say how to get one.
                eprintln!(
                    "holaf-ui: this build is Wayland-only (no X11 backend compiled in), \
                     and WAYLAND_DISPLAY is unset."
                );
                eprintln!(
                    "           For an X11-only session, rebuild with: cargo build -p holaf-ui \
                     --features x11"
                );
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_flag_is_parsed() {
        let args = parse_args(["--config", "/tmp/x.json"].iter().map(|s| s.to_string())).unwrap();
        assert_eq!(args.config, Some(PathBuf::from("/tmp/x.json")));
        let args = parse_args(std::iter::empty()).unwrap();
        assert_eq!(args.config, None);
    }

    #[test]
    fn the_always_on_top_flags_are_parsed() {
        let args = parse_args(["--always-on-top"].iter().map(|arg| arg.to_string())).unwrap();
        assert_eq!(args.always_on_top, Some(true));
        let args = parse_args(["--no-always-on-top"].iter().map(|arg| arg.to_string())).unwrap();
        assert_eq!(args.always_on_top, Some(false));
        assert_eq!(parse_args(std::iter::empty()).unwrap().always_on_top, None);
    }

    #[test]
    fn bad_arguments_are_reported_not_panicked() {
        assert!(parse_args(["--config"].iter().map(|s| s.to_string())).is_err());
        assert!(parse_args(["--nope"].iter().map(|s| s.to_string())).is_err());
        let help = parse_args(["--help"].iter().map(|s| s.to_string())).unwrap_err();
        assert!(help.contains("usage: holaf-ui"));
    }

    /// A configured controller that is **not there** must not fail the app: the
    /// status bar says so, the port list is still published for the picker, and
    /// the retry loop keeps *looking* (instead of hammering every frame).
    ///
    /// Runs in both worlds on purpose: on a desktop the ALSA sequencer answers
    /// and the lookup finds nothing ("no MIDI input named …"); in a container
    /// without `/dev/snd/seq` the port *list* fails first. The user-visible outcome
    /// is the same.
    #[cfg(feature = "midi")]
    #[test]
    fn a_missing_controller_is_reported_and_retried_not_fatal() {
        use std::time::{Duration, Instant};

        let mut state = AppState::demo();
        // A whole ALSA name, as an older config stored it: the status must name the
        // *identity* (the part that could come back) and the message must not
        // promise to re-open a name that cannot exist any more.
        let missing = "holaf-ui:no-such-controller 255:0";
        state.midi_port_request = Some(missing.to_string());
        state.midi_port_auto = false;
        let mut device = MidiDevice::new(state.midi_port_request.clone());

        let now = Instant::now();
        device.pump(&mut state, now);
        assert!(!state.midi_connected, "nothing was opened");
        assert!(!device.runtime.is_open());
        assert_eq!(state.midi_port_name, None);
        let line = state.status.clone().expect("the status bar explains it");
        assert!(line.contains("holaf-ui:no-such-controller"), "{line}");
        // Either the list was readable (and is offered to the picker) or the
        // reason it was not is published: never a silent void.
        assert!(
            !state.midi_ports.is_empty() || state.midi_ports_error.is_some(),
            "the picker needs either the ports or the reason"
        );
        // The retry has a floor (2 s): half a second later nothing is attempted
        // again, so a missing controller does not spin every frame.  (When the
        // sequencer itself is missing, the *list* failed and no lookup was tried at
        // all — the backoff is 10 s there, see `probe`.)
        let probed = state.midi_ports_error.is_none();
        if probed {
            let attempted_at = device
                .runtime
                .last_attempt()
                .expect("the first attempt is recorded");
            device.pump(&mut state, now + Duration::from_millis(500));
            assert_eq!(
                device.runtime.last_attempt(),
                Some(attempted_at),
                "no attempt before the retry interval"
            );
            let ports = state.midi_ports.clone();
            let mut clock = device.runtime.clone();
            assert_eq!(
                clock.attempt(&ports, attempted_at + std::time::Duration::from_millis(1999)),
                holaf_ui::midi::PortAttempt::Nothing,
                "not due one millisecond early"
            );
            assert!(
                matches!(
                    clock.attempt(&ports, attempted_at + holaf_ui::midi::RETRY_INTERVAL),
                    holaf_ui::midi::PortAttempt::Missed(_)
                ),
                "due again after the interval - and it is a lookup, not a doomed open"
            );
        }
        assert!(!state.midi_connected, "and nothing was opened in between");

        // Selecting "No controller" stops the loop altogether.
        state.apply(holaf_ui::app::UiAction::MidiPortSelected { name: None });
        device.pump(&mut state, now + Duration::from_secs(6));
        assert_eq!(device.runtime.desired(), None);
        assert_eq!(
            device.runtime.attempt(&[], now + Duration::from_secs(8)),
            holaf_ui::midi::PortAttempt::Nothing
        );
        assert_eq!(state.midi_port_request, None);
    }

    /// The boot race of the report: the window opens before `/dev/snd/seq` is ready,
    /// so the startup listing is empty and the controller must **not** stay mute for
    /// the whole session.
    #[cfg(feature = "midi")]
    #[test]
    fn an_empty_port_list_at_startup_does_not_disable_the_controller_for_the_session() {
        let mut state = AppState::demo();
        // A fresh config: `ui_rust.midi_port` absent, the automatic pick is allowed.
        assert!(state.midi_port_auto);
        assert_eq!(state.midi_port_request, None);
        // …and nothing is visible yet (what `main` sees in a container, or on a
        // desktop whose sequencer is still coming up).
        state.midi_ports.clear();
        assert!(!auto_select_midi_port(&mut state));
        assert_eq!(state.midi_port_request, None, "nothing was adopted");
        assert!(state.midi_port_auto, "and the automatic pick is still allowed");

        // The box appears at the next probe (2 s later): the shell retries.
        state.midi_ports = vec!["MIDI Mix:MIDI Mix MIDI 1 28:0".to_string()];
        assert!(auto_select_midi_port(&mut state));
        assert_eq!(
            state.midi_port_request.as_deref(),
            Some("MIDI Mix:MIDI Mix MIDI 1"),
            "the *identity* is adopted, so the next reboot keeps working"
        );
        assert!(!state.midi_port_auto, "the choice is now the user's");
        // The runtime follows at the same moment instead of one frame later.
        let mut runtime = holaf_ui::midi::MidiRuntime::new(state.midi_port_request.clone());
        assert!(
            matches!(
                runtime.attempt(&state.midi_ports, std::time::Instant::now()),
                holaf_ui::midi::PortAttempt::Open(_)
            ),
            "the adopted identity resolves against the list that was just read"
        );
        // An explicit "No controller" is never overridden by that retry.
        let mut off = AppState::demo();
        off.midi_port_auto = false;
        off.midi_ports = vec!["MIDI Mix:MIDI Mix MIDI 1 24:0".to_string()];
        assert!(!auto_select_midi_port(&mut off));
        assert_eq!(off.midi_port_request, None);
        off.strips.clear();
        state.strips.clear();
    }
}
