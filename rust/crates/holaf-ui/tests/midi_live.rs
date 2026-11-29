// The port itself only exists with the `midi` feature (`midir`).
#![cfg(feature = "midi")]

//! Live harness for the **device side** of the MIDI port: `MidiPort::open`,
//! `ports()`, the reconnection state machine against a real ALSA sequencer.
//!
//! # Why every test here may skip
//!
//! `midir` talks to the ALSA **sequencer** (`/dev/snd/seq`).  A container
//! without `/dev/snd/seq` — and without `CAP_SYS_MODULE` to load `snd-seq` — has
//! no sequencer at all, and *no* virtual port can be created either (`midir`'s
//! `create_virtual`, `snd-virmidi` and `snd-aloop` all need the kernel side).
//! That is the case of the container this work was done in, so each test asks
//! [`sequencer_available`] first and returns early with an explicit
//! `eprintln!` when the answer is no.  On a desktop the same tests run for real:
//!
//! ```bash
//! cd rust && cargo test -p holaf-ui --test midi_live -- --nocapture
//! ```
//!
//! # What it proves when it can run
//!
//! 1. `ports()` lists inputs and outputs by exact name (what `--midi-list`
//!    prints and what the port picker shows);
//! 2. opening a name that does not exist fails with a message naming it — the
//!    "my controller is unplugged" path, which must be a status line, not a
//!    crash;
//! 3. a **virtual** port created by this test (midir's `VirtualOutput`, i.e. the
//!    same trick as `snd-virmidi`, without the kernel module) is opened through
//!    `MidiPort`, a CC 19 / value 100 is written into it, and `drain()` returns
//!    exactly that [`MidiMessage::Control`] — the whole device path, minus the
//!    hardware;
//! 4. the reconnection policy then reflects a real port: `MidiRuntime` opens it,
//!    is not due again while it is open, and retries after `on_lost`;
//! 5. a message **wakes the UI thread** (`MidiPort::open_with_wake`): that is
//!    what makes a MIDI fader follow as fast as the mouse instead of waiting for
//!    the next 40 ms vumeter tick.

use holaf_ui::midi::{
    port_identity, MidiMessage, MidiPort, MidiRuntime, MidiVirtualSource, PortAttempt,
    RETRY_INTERVAL,
};

/// Is there an ALSA sequencer to talk to?  `MidiPort::ports()` is the only honest
/// answer: it is the same call the UI makes at startup.
fn sequencer_available() -> bool {
    match MidiPort::ports() {
        Ok(_) => true,
        Err(err) => {
            eprintln!("SKIP: no ALSA sequencer on this machine ({err})");
            eprintln!("      (/dev/snd/seq missing: load `snd-seq`, or run outside the container)");
            false
        }
    }
}

#[test]
fn the_port_list_is_readable_and_names_are_exact() {
    if !sequencer_available() {
        return;
    }
    let ports = MidiPort::ports().expect("the sequencer answers");
    // A desktop always exposes at least `Midi Through`; a bare container with a
    // sequencer may expose nothing at all, which is not a failure of this crate.
    println!("inputs:  {:?}", ports.inputs);
    println!("outputs: {:?}", ports.outputs);
    for name in ports.inputs.iter().chain(ports.outputs.iter()) {
        assert!(!name.is_empty(), "a port name is never empty");
        assert_eq!(name.trim(), name, "names are returned verbatim: {name:?}");
    }
    // The listing is what the picker shows, so it must not include duplicates of
    // the same direction.
    let mut inputs = ports.inputs.clone();
    inputs.sort();
    inputs.dedup();
    assert_eq!(inputs.len(), ports.inputs.len(), "{:?}", ports.inputs);
}

#[test]
fn opening_a_port_that_does_not_exist_is_an_error_not_a_panic() {
    if !sequencer_available() {
        return;
    }
    let error = MidiPort::open("holaf-ui:no-such-controller 255:0")
        .expect_err("a missing port cannot be opened");
    println!("open error: {error}");
    assert!(
        error.contains("holaf-ui") || error.contains("no MIDI input"),
        "the message names the port or says why: {error}"
    );
    // And the runtime keeps the wish *as an identity*, so the retry loop will pick
    // the controller up when it comes back — even under another ALSA client id.
    let mut runtime = MidiRuntime::new(Some("holaf-ui:no-such-controller 255:0".to_string()));
    let now = std::time::Instant::now();
    let ports = MidiPort::input_names().unwrap_or_default();
    assert!(matches!(
        runtime.attempt(&ports, now),
        PortAttempt::Missed(_)
    ));
    runtime.on_failed(error);
    let line = runtime.status_line().unwrap();
    assert!(!line.contains("retrying every"), "{line}");
    assert_eq!(runtime.desired_identity(), Some("holaf-ui:no-such-controller"));
}

/// The full path with a **virtual** port: `MidiVirtualSource` creates an output
/// that other clients see as an input, `MidiPort::open` connects to it, and a CC
/// written into it comes out of `drain()`.
#[test]
fn a_virtual_controller_drives_the_port() {
    if !sequencer_available() {
        return;
    }
    let short_name = format!("holaf-ui-test-{}", std::process::id());
    let mut source = match MidiVirtualSource::create(&short_name) {
        Ok(source) => source,
        // A sequencer that refuses virtual ports (a locked-down container) is not
        // a bug in this crate.
        Err(err) => {
            eprintln!("SKIP: cannot create a virtual port ({err})");
            return;
        }
    };
    let name = source.alsa_name().to_string();
    println!("virtual port visible as {name:?}");

    let port = MidiPort::open(&name).expect("the virtual port can be opened");
    assert_eq!(port.name(), name);
    // Let the ALSA subscription settle, then play a MIDI Mix fader.
    std::thread::sleep(std::time::Duration::from_millis(50));
    source
        .send(MidiMessage::Control {
            channel: 0,
            control: 19,
            value: 100,
        })
        .expect("the virtual write");

    let mut received = Vec::new();
    for _ in 0..40 {
        received.extend(
            port.drain()
                .into_iter()
                .filter_map(|event| match event {
                    holaf_ui::midi::MidiEvent::Message(message) => Some(message),
                    _ => None,
                }),
        );
        if !received.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(
        received.contains(&MidiMessage::Control {
            channel: 0,
            control: 19,
            value: 100
        }),
        "CC 19 / 100 must come out of the port, got {received:?}"
    );
    // Clock and sysex are filtered out by `MidiMessage::parse`: a controller that
    // sends them must not drown the mapping table.
    source.send_bytes(&[0xF8]).expect("a clock message");
    source.send_bytes(&[0xF0, 0x7E, 0x00, 0xF7]).expect("a sysex");
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(
        port.drain().is_empty(),
        "clock/sysex must not surface as messages"
    );
    // The LED path accepts a write (the virtual port has an output side).
    port.send(MidiMessage::Note {
        channel: 0,
        note: 24,
        velocity: 127,
    });

    // The runtime reflects the real port, by identity (what the config stores).
    let start = std::time::Instant::now();
    let identity = port_identity(&name).identity.clone();
    let ports = MidiPort::input_names().expect("the sequencer answers");
    let mut runtime = MidiRuntime::new(Some(identity));
    assert_eq!(
        runtime.attempt(&ports, start),
        PortAttempt::Open(name.clone())
    );
    runtime.on_opened(&name);
    assert!(runtime.is_open());
    assert_eq!(
        runtime.attempt(&ports, start + RETRY_INTERVAL),
        PortAttempt::Nothing,
        "still open"
    );
    runtime.on_lost("unplugged");
    assert_eq!(
        runtime.attempt(&ports, start + RETRY_INTERVAL * 2),
        PortAttempt::Open(name.clone())
    );
}

/// A message must wake the window: `open_with_wake` gives the reader thread the
/// `egui::Context`, whose `request_repaint()` schedules a frame immediately.
/// Without it a knob sweep is only *painted* 25 times a second (the vumeter
/// tick), which is the "saccadé" the user reported while the mouse stayed smooth.
#[test]
fn a_message_wakes_the_ui_thread() {
    if !sequencer_available() {
        return;
    }
    let short_name = format!("holaf-ui-wake-{}", std::process::id());
    let mut source = match MidiVirtualSource::create(&short_name) {
        Ok(source) => source,
        Err(err) => {
            eprintln!("SKIP: cannot create a virtual port ({err})");
            return;
        }
    };
    let name = source.alsa_name().to_string();
    let ctx = egui::Context::default();
    let port = MidiPort::open_with_wake(&name, Some(ctx.clone())).expect("the port opens");
    // Nothing happened yet: the UI is idle.
    assert!(!ctx.has_requested_repaint(), "no message, no wake-up");
    std::thread::sleep(std::time::Duration::from_millis(50));
    source
        .send(MidiMessage::Control {
            channel: 0,
            control: 7,
            value: 64,
        })
        .expect("the virtual write");
    let mut woken = false;
    for _ in 0..40 {
        if ctx.has_requested_repaint() {
            woken = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(woken, "a MIDI message must request a repaint");
    // …and the message is there to be applied by that frame.
    assert!(port.drain().iter().any(|event| matches!(
        event,
        holaf_ui::midi::MidiEvent::Message(MidiMessage::Control { value: 64, .. })
    )));
}

/// The bug report, end to end on a real sequencer: the controller disappears and
/// comes back under **another ALSA client id**, and the identity the config stores
/// finds it again.
///
/// Skipped when the platform will not give the second instance a new id (the
/// sequencer may reuse the freed one), because then the case under test does not
/// exist — the identity match is asserted either way.
#[test]
fn a_controller_that_comes_back_under_another_client_id_is_found_again() {
    if !sequencer_available() {
        return;
    }
    let short_name = format!("holaf-ui-replug-{}", std::process::id());
    let first = match MidiVirtualSource::create(&short_name) {
        Ok(source) => source,
        Err(err) => {
            eprintln!("SKIP: cannot create a virtual port ({err})");
            return;
        }
    };
    let first_name = first.alsa_name().to_string();
    let identity = port_identity(&first_name).identity.clone();
    println!("first appearance: {first_name:?}, identity {identity:?}");
    let start = std::time::Instant::now();
    // What `ui_rust.midi_port` holds after the first session: the identity.
    let mut runtime = MidiRuntime::new(Some(identity.clone()));
    let ports = MidiPort::input_names().expect("the sequencer answers");
    assert_eq!(
        runtime.attempt(&ports, start),
        PortAttempt::Open(first_name.clone())
    );
    runtime.on_opened(&first_name);
    assert!(runtime.is_open());

    // Unplugged.
    drop(first);
    let mut vanished = false;
    for _ in 0..40 {
        if !MidiPort::input_names()
            .unwrap_or_default()
            .iter()
            .any(|name| port_identity(name).full == port_identity(&first_name).full)
        {
            vanished = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if !vanished {
        eprintln!("SKIP: the virtual port did not disappear from the list");
        return;
    }
    runtime.on_lost("unplugged");
    let ports = MidiPort::input_names().unwrap_or_default();
    assert!(
        matches!(
            runtime.attempt(&ports, start + RETRY_INTERVAL),
            PortAttempt::Missed(_)
        ),
        "an absent controller is looked for, not re-opened"
    );

    // Plugged back in: same box, same identity, new client id.
    let second = MidiVirtualSource::create(&short_name).expect("the virtual port comes back");
    let second_name = second.alsa_name().to_string();
    println!("second appearance: {second_name:?}");
    assert_eq!(
        port_identity(&second_name).identity,
        identity,
        "the identity is what survives"
    );
    if port_identity(&second_name).ids == port_identity(&first_name).ids {
        eprintln!("note: the sequencer reused the same client id, the id change is not exercised");
    }
    let ports = MidiPort::input_names().unwrap_or_default();
    assert_eq!(
        runtime.attempt(&ports, start + RETRY_INTERVAL * 2),
        PortAttempt::Open(second_name.clone())
    );
    runtime.on_opened(&second_name);
    assert!(runtime.is_open());
    assert_eq!(runtime.desired_identity(), Some(identity.as_str()));
}
