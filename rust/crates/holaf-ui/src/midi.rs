//! MIDI control — the Rust twin of `src/backend/midi_engine.py` + the
//! `on_midi_message_received` slot of the Qt main window.
//!
//! # What the Qt UI does
//!
//! One `mido` input port is opened, `assigned_apps`-style per-strip mappings are
//! stored in `config.json` (`midi_volume` / `midi_mute` / `midi_mono`, each
//! `{type, channel, control|note}`), a lookup table is keyed by
//! `(type, channel, identifier)`, and:
//!
//! * a **control change** bound to `volume` sets `volume = value / 127`;
//! * a **note on** bound to `mute`/`mono` toggles on press (`velocity > 0`) and
//!   ignores the release — a launchpad/Akai button sends both;
//! * `send_feedback` writes the LED back (`note_on` velocity 127/0, or a CC
//!   value of 127/0 for controllers that use CC for LEDs);
//! * learning captures the **first** relevant message (`control_change` or
//!   `note_on`/`note_off`), then leaves learn mode and stores the mapping.
//!
//! # What is implemented here
//!
//! The **whole policy** is pure and always compiled: [`MidiMessage::parse`]
//! (raw bytes → message), [`MidiMap`] (the lookup table), [`decode`] (message →
//! [`UiAction`]), [`feedback`] (state → LED message), [`port_identity`]/
//! [`resolve_port`] (which of the announced ports is *our* controller) and
//! [`MidiRuntime`] (reconnection state machine).  The device I/O
//! is behind the `midi` feature (the `port` submodule), **on by default** because the MIDI Mix
//! is the primary controller of this mixer: a machine without an ALSA sequencer
//! still starts, and says why in the status notice.  `--no-default-features` drops
//! it (the mixer then keeps working exactly as before, and the pure rules stay
//! unit tested: `cargo test -p holaf-ui` runs them everywhere).
//!
//! ## The port side (`--features midi`)
//!
//! `midir` (0.11) is the cross-platform crate the Python `mido`+`python-rtmidi`
//! pair was replaced with: one input port for listening, one output port for the
//! LED feedback, and one thread that forwards messages through a channel.  Two
//! limitations are documented there: a controller that only exposes a *combined*
//! port needs both directions on the same client, and `midir` reports ports by
//! name.
//!
//! ## Which port, and what happens when it goes away
//!
//! [`choose_port`] is the pure selection rule and [`MidiRuntime`] the pure
//! connection state machine (closed / open / failed, retried every
//! [`RETRY_INTERVAL`]).  Both are compiled and tested without ALSA, so the
//! "controller unplugged → retry every 2 s → reconnect" behaviour is asserted in
//! the unit tests instead of being hoped for on the user's desk.  The shell
//! (`main.rs`) is the only place that touches a device.
//!
//! The name `midir` reports is **not** stable: ALSA appends the sequencer's client
//! and port ids (`"MIDI Mix:MIDI Mix MIDI 1 24:0"`), which change at every reboot
//! and every re-plug.  [`port_identity`] strips them, [`resolve_port`] is the one
//! cascade that matches a wanted port against the live list (exact name, then
//! identity, then a unique case-insensitive match), and the config stores the
//! **identity** — which is why the controller survives a restart.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use holaf_core::model::Strip;

use crate::app::UiAction;

/// Controller values are 7-bit (`value / 127` is the Qt volume law).
pub const CC_MAX: u8 = 127;

/// How often a lost or absent controller is looked for again.
///
/// A MIDI controller is a USB device: unplugging it mid-set must not need a
/// restart of the mixer, and re-plugging it must bring the faders back within a
/// couple of seconds.  Two seconds is short enough to feel automatic and long
/// enough that a missing device is not probed 60 times per second.
pub const RETRY_INTERVAL: Duration = Duration::from_millis(2000);

/// Which controller property a mapping drives (`midi_volume` & co. in
/// `config.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MidiTarget {
    Volume,
    Mute,
    Mono,
}

impl MidiTarget {
    pub const ALL: [MidiTarget; 3] = [MidiTarget::Volume, MidiTarget::Mute, MidiTarget::Mono];

    pub fn as_str(self) -> &'static str {
        match self {
            MidiTarget::Volume => "volume",
            MidiTarget::Mute => "mute",
            MidiTarget::Mono => "mono",
        }
    }

    /// The `config.json` key the mapping is stored under (same as Python).
    pub fn config_key(self) -> &'static str {
        match self {
            MidiTarget::Volume => "midi_volume",
            MidiTarget::Mute => "midi_mute",
            MidiTarget::Mono => "midi_mono",
        }
    }

    pub fn from_config_key(key: &str) -> Option<Self> {
        match key {
            "midi_volume" => Some(MidiTarget::Volume),
            "midi_mute" => Some(MidiTarget::Mute),
            "midi_mono" => Some(MidiTarget::Mono),
            _ => None,
        }
    }
}

/// The two message shapes the mixer binds to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageKind {
    ControlChange,
    Note,
}

impl MessageKind {
    /// The `type` string `config.json` uses (`mido`'s names).
    pub fn as_config_str(self) -> &'static str {
        match self {
            MessageKind::ControlChange => "control_change",
            // `note_on` is what the Python learn stored for both note shapes.
            MessageKind::Note => "note_on",
        }
    }

    pub fn from_config_str(kind: &str) -> Option<Self> {
        match kind {
            "control_change" => Some(MessageKind::ControlChange),
            "note_on" | "note_off" => Some(MessageKind::Note),
            _ => None,
        }
    }
}

/// One channel-voice message the mixer understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MidiMessage {
    Control { channel: u8, control: u8, value: u8 },
    Note { channel: u8, note: u8, velocity: u8 },
}

impl MidiMessage {
    /// Decode a 3-byte channel-voice message.
    ///
    /// `0x90`–`0x9F` is a note on (a `note_on` with velocity 0 is a release,
    /// which is exactly what a controller sends when the button comes back up),
    /// `0x80`–`0x8F` is an explicit note off, `0xB0`–`0xBF` a control change.
    /// Anything else (clock, active sensing, program change, sysex) is `None`:
    /// the mixer has nothing to bind those to.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 3 {
            return None;
        }
        let status = bytes[0];
        if status & 0x80 == 0 {
            return None; // running status is not decoded: `midir` always sends the status byte
        }
        let channel = status & 0x0F;
        let data1 = bytes[1] & 0x7F;
        let data2 = bytes[2] & 0x7F;
        match status & 0xF0 {
            0x90 => Some(MidiMessage::Note {
                channel,
                note: data1,
                velocity: data2,
            }),
            0x80 => Some(MidiMessage::Note {
                channel,
                note: data1,
                velocity: 0,
            }),
            0xB0 => Some(MidiMessage::Control {
                channel,
                control: data1,
                value: data2,
            }),
            _ => None,
        }
    }

    /// The bytes [`Self::parse`] would read back (used for the LED feedback).
    pub fn to_bytes(self) -> Vec<u8> {
        match self {
            MidiMessage::Control {
                channel,
                control,
                value,
            } => vec![0xB0 | (channel & 0x0F), control & 0x7F, value & 0x7F],
            MidiMessage::Note {
                channel,
                note,
                velocity,
            } => vec![0x90 | (channel & 0x0F), note & 0x7F, velocity & 0x7F],
        }
    }

    pub fn kind(self) -> MessageKind {
        match self {
            MidiMessage::Control { .. } => MessageKind::ControlChange,
            MidiMessage::Note { .. } => MessageKind::Note,
        }
    }

    pub fn channel(self) -> u8 {
        match self {
            MidiMessage::Control { channel, .. } | MidiMessage::Note { channel, .. } => channel,
        }
    }

    /// The CC number, or the note number — the half of the key that is not the
    /// message type (`(type, channel, identifier)` in Python).
    pub fn identifier(self) -> u8 {
        match self {
            MidiMessage::Control { control, .. } => control,
            MidiMessage::Note { note, .. } => note,
        }
    }

    /// CC value, or note velocity.
    pub fn value(self) -> u8 {
        match self {
            MidiMessage::Control { value, .. } => value,
            MidiMessage::Note { velocity, .. } => velocity,
        }
    }
}

/// One stored mapping (`midi_volume` & co.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Binding {
    pub kind: MessageKind,
    pub channel: u8,
    pub control: Option<u8>,
    pub note: Option<u8>,
}

impl Binding {
    /// A `control_change` mapping.
    pub fn control(channel: u8, control: u8) -> Self {
        Self {
            kind: MessageKind::ControlChange,
            channel,
            control: Some(control),
            note: None,
        }
    }

    /// A `note_on` mapping (what a learn captures for both note shapes).
    pub fn note(channel: u8, note: u8) -> Self {
        Self {
            kind: MessageKind::Note,
            channel,
            control: None,
            note: Some(note),
        }
    }

    /// The configured identifier (control or note), if any.
    pub fn identifier(self) -> Option<u8> {
        self.control.or(self.note)
    }

    /// Short label for the UI (`CC 61`, `N 24`) — what the MIDI button shows
    /// for a moment after a successful learn.
    pub fn short_label(self) -> String {
        match self.kind {
            MessageKind::ControlChange => format!("CC {}", self.control.unwrap_or(0)),
            MessageKind::Note => format!("N {}", self.note.unwrap_or(0)),
        }
    }

    /// Long label for a tooltip / status line (`CC 61 ch.1`).
    pub fn describe(self) -> String {
        format!(
            "{} ch.{}",
            self.short_label(),
            // The file stores the 0-based channel; humans count from 1.
            self.channel + 1
        )
    }

    pub fn matches(self, message: MidiMessage) -> bool {
        self.kind == message.kind()
            && self.channel == message.channel()
            && self.identifier() == Some(message.identifier())
    }

    /// `{type, channel, control|note}` — the `config.json` shape the PySide UI
    /// writes (and the only one it reads).
    pub fn to_json(self) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        object.insert("type".to_string(), self.kind.as_config_str().into());
        object.insert("channel".to_string(), self.channel.into());
        if let Some(control) = self.control {
            object.insert("control".to_string(), control.into());
        }
        if let Some(note) = self.note {
            object.insert("note".to_string(), note.into());
        }
        serde_json::Value::Object(object)
    }

    /// Read one `config.json` mapping.  A malformed entry is `None` (a mapping
    /// nobody can honour is worse than no mapping: it would swallow messages).
    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        let object = value.as_object()?;
        let kind = MessageKind::from_config_str(object.get("type")?.as_str()?)?;
        let channel = object.get("channel")?.as_u64()?;
        if channel > 15 {
            return None;
        }
        let read = |key: &str| -> Option<u8> {
            object
                .get(key)
                .and_then(serde_json::Value::as_u64)
                .filter(|value| *value <= 127)
                .map(|value| value as u8)
        };
        let control = read("control");
        let note = read("note");
        match kind {
            MessageKind::ControlChange => {
                control.map(|control| Self::control(channel as u8, control))
            }
            MessageKind::Note => note.map(|note| Self::note(channel as u8, note)),
        }
    }

    /// Read a **bare number** mapping (`"midi_volume": 61`).
    ///
    /// Neither the Python `Strip.to_dict` nor this crate ever writes that shape
    /// (both write `{type, channel, control|note}` — see [`Self::to_json`]), but a
    /// hand-edited config can contain one, and the Qt side crashes on it
    /// (`TypeError: 'int' object is not subscriptable`) instead of ignoring it.
    /// Accepting it costs three lines and turns "my Mix fader stopped working"
    /// into "the mapping was read".  Channel 0 and the target's natural message
    /// shape are assumed: a volume knob is a CC, a mute/mono button a note.
    pub fn from_legacy_number(target: MidiTarget, value: &serde_json::Value) -> Option<Self> {
        let number = u8::try_from(value.as_u64()?).ok().filter(|n| *n <= 127)?;
        Some(match target {
            MidiTarget::Volume => Self::control(0, number),
            MidiTarget::Mute | MidiTarget::Mono => Self::note(0, number),
        })
    }
}

/// One binding, with the strip it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StripBinding {
    pub uid: &'static str,
    pub target: MidiTarget,
    pub binding: Binding,
}

/// The lookup table (`_rebuild_midi_lookup`).
///
/// Keyed by `(kind, channel, identifier)`; a mapping that two strips claim is
/// resolved by the **last** strip in the list, exactly like the Python dict
/// assignment overwriting the earlier entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MidiMap {
    entries: HashMap<(MessageKind, u8, u8), (String, MidiTarget)>,
}

impl MidiMap {
    /// Build the table from `(uid, target, binding)` triples.
    pub fn new<'a>(bindings: impl IntoIterator<Item = (&'a str, MidiTarget, Binding)>) -> Self {
        let mut map = Self::default();
        for (uid, target, binding) in bindings {
            if let Some(identifier) = binding.identifier() {
                map.entries.insert(
                    (binding.kind, binding.channel, identifier),
                    (uid.to_string(), target),
                );
            }
        }
        map
    }

    /// The Python `_rebuild_midi_lookup` over the strips + their config entries.
    pub fn from_strips(
        strips: &[Strip],
        bindings: &HashMap<String, Vec<(MidiTarget, Binding)>>,
    ) -> Self {
        let mut collect = Vec::new();
        for strip in strips {
            let Some(entries) = bindings.get(&strip.uid) else {
                continue;
            };
            for (target, binding) in entries {
                collect.push((strip.uid.as_str(), *target, *binding));
            }
        }
        Self::new(collect)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// What `message` drives, if anything.
    pub fn lookup(&self, message: MidiMessage) -> Option<(&str, MidiTarget)> {
        self.entries
            .get(&(message.kind(), message.channel(), message.identifier()))
            .map(|(uid, target)| (uid.as_str(), *target))
    }
}

/// What one incoming message must do.
#[derive(Debug, Clone, PartialEq)]
pub enum MidiOutcome {
    /// Perform this UI action (already carrying the clamped value / the toggled
    /// state read from the model).
    Action(UiAction),
    /// Learning captured the mapping (the caller stores it in `config.json`).
    Learned {
        uid: String,
        target: MidiTarget,
        binding: Binding,
    },
    /// A mapped message that needs no new action (a button **release**, for
    /// instance: the toggle happened on the press).
    Ignored,
}

/// Decode one message against the map.
///
/// * learn mode wins over the table: the first bindable message defines the
///   mapping (Python `_process_learn`);
/// * `volume` uses `value / 127` and is applied **as it arrives** — no throttle
///   here.  A knob sends a few hundred messages per second and every one of them
///   is the truth about where the knob is; the engine side already coalesces
///   (`AppState::volumes`, 25 Hz, last value wins), so dropping messages at this
///   level could only ever *lose* the final position of a gesture and make the
///   fader arrive short of where the knob stopped;
/// * `mute` / `mono` toggle on press only (`velocity > 0`), which is what makes
///   a two-event button behave like a button instead of a double toggle.
pub fn decode(
    map: &MidiMap,
    message: MidiMessage,
    learning: Option<(&str, MidiTarget)>,
    strips: &[Strip],
) -> MidiOutcome {
    if let Some((uid, target)) = learning {
        let binding = match message {
            MidiMessage::Control {
                channel, control, ..
            } => Binding::control(channel, control),
            MidiMessage::Note { channel, note, .. } => Binding::note(channel, note),
        };
        return MidiOutcome::Learned {
            uid: uid.to_string(),
            target,
            binding,
        };
    }
    let Some((uid, target)) = map.lookup(message) else {
        return MidiOutcome::Ignored;
    };
    let Some(strip) = strips.iter().find(|strip| strip.uid == uid) else {
        return MidiOutcome::Ignored;
    };
    match target {
        MidiTarget::Volume => MidiOutcome::Action(UiAction::Volume {
            uid: uid.to_string(),
            volume: cc_to_volume(message.value()),
        }),
        MidiTarget::Mute => {
            if message.value() == 0 {
                // Button release: the toggle already happened on the press.
                return MidiOutcome::Ignored;
            }
            MidiOutcome::Action(UiAction::Mute {
                uid: uid.to_string(),
                mute: !strip.mute,
            })
        }
        MidiTarget::Mono => {
            if message.value() == 0 {
                return MidiOutcome::Ignored;
            }
            MidiOutcome::Action(UiAction::Mono {
                uid: uid.to_string(),
                mono: !strip.is_mono,
            })
        }
    }
}

/// `value / 127` — the Qt volume law, clamped to `0..=1`.
pub fn cc_to_volume(value: u8) -> f32 {
    (value.min(CC_MAX) as f32) / (CC_MAX as f32)
}

/// The LED message for a button state (`send_feedback`): full velocity/value to
/// light it, zero to clear it — on the **same** message shape the button sends,
/// so the controller's LED follows its own binding.
pub fn feedback(binding: Binding, active: bool) -> MidiMessage {
    let level = if active { CC_MAX } else { 0 };
    match binding.kind {
        MessageKind::ControlChange => MidiMessage::Control {
            channel: binding.channel,
            control: binding.control.unwrap_or(0),
            value: level,
        },
        MessageKind::Note => MidiMessage::Note {
            channel: binding.channel,
            note: binding.note.unwrap_or(0),
            velocity: level,
        },
    }
}

/// Which button states a strip must mirror on its controller
/// (`_restore_button_states`): every `mute` / `mono` mapping, with its state.
pub fn button_feedback(
    strips: &[Strip],
    bindings: &HashMap<String, Vec<(MidiTarget, Binding)>>,
) -> Vec<MidiMessage> {
    let mut messages = Vec::new();
    for strip in strips {
        let Some(entries) = bindings.get(&strip.uid) else {
            continue;
        };
        for (target, binding) in entries {
            match target {
                MidiTarget::Mute => messages.push(feedback(*binding, strip.mute)),
                MidiTarget::Mono => messages.push(feedback(*binding, strip.is_mono)),
                MidiTarget::Volume => {}
            }
        }
    }
    messages
}

// ---------------------------------------------------------------------------
// Port identity — the part of a port name that survives a reboot
// ---------------------------------------------------------------------------

/// A MIDI port name split into the part that is stable and the part that is not.
///
/// `midir`/ALSA announce a port as `<client>:<port> <client id>:<port id>`, for
/// example `"MIDI Mix:MIDI Mix MIDI 1 24:0"` (the string `MidiVirtualSource` hands
/// back as `alsa_name`).  The two numbers are handed out by the
/// sequencer: they change at **every** reboot and at every re-plug, so a
/// controller remembered under its full name is lost for good the first time the
/// machine restarts — and the retry loop then re-opens, once every two seconds
/// for ever, a name that can never come back.
///
/// The *identity* is the name with those ids stripped.  It is what the config
/// stores and what the retry loop waits for; the ids are kept as a hint only (an
/// exact name is still tried first, so the common case stays one comparison) and
/// are **never compared**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortIdentity {
    /// The name exactly as ALSA announces it (trimmed).
    pub full: String,
    /// [`Self::full`] without the trailing ` <client id>:<port id>`.
    pub identity: String,
    /// The ` <client id>:<port id>` suffix that was stripped, when there was one.
    pub ids: Option<String>,
}

impl PortIdentity {
    /// The same port, whatever ids the sequencer gave it this time?
    pub fn same_port(&self, other: &str) -> bool {
        self.identity == port_identity(other).identity
    }

    /// One line for a log, a status notice or `--midi-list`: the raw name, plus
    /// the identity whenever the two differ.
    pub fn describe(&self) -> String {
        match &self.ids {
            Some(ids) => format!(
                "{:?} (identity {:?}, ALSA ids {ids})",
                self.full, self.identity
            ),
            None => format!("{:?}", self.full),
        }
    }
}

/// Split a raw ALSA port name into a [`PortIdentity`] — pure, no ALSA call.
///
/// A trailing `<digits>:<digits>` token is the sequencer's client/port id and is
/// extracted as a hint; the rest, trimmed, is the identity.  Everything that is
/// not exactly that shape (`"24:"`, `"a:0"`, `"24:0:1"`, a name that is *only*
/// ids, no suffix at all) leaves `identity == full`, so a hand-written config name
/// or an odd driver naming is passed through untouched.
///
/// ```
/// # use holaf_ui::midi::port_identity;
/// let id = port_identity(" MIDI Mix:MIDI Mix MIDI 1 24:0 ");
/// assert_eq!(id.identity, "MIDI Mix:MIDI Mix MIDI 1");
/// assert_eq!(id.ids.as_deref(), Some("24:0"));
/// ```
pub fn port_identity(raw: &str) -> PortIdentity {
    let full = raw.trim();
    match trailing_alsa_ids(full) {
        Some((identity, ids)) => PortIdentity {
            full: full.to_string(),
            identity: identity.to_string(),
            ids: Some(ids.to_string()),
        },
        None => PortIdentity {
            full: full.to_string(),
            identity: full.to_string(),
            ids: None,
        },
    }
}

/// `"MIDI Mix MIDI 1 24:0"` → `("MIDI Mix MIDI 1", "24:0")`; `None` when the
/// last token is not `<digits>:<digits>` or when nothing would be left of the
/// name.
fn trailing_alsa_ids(name: &str) -> Option<(&str, &str)> {
    let (rest, ids) = name.rsplit_once(' ')?;
    let (client, port) = ids.split_once(':')?;
    let numeric = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if !numeric(client) || !numeric(port) {
        return None;
    }
    let rest = rest.trim_end();
    if rest.is_empty() {
        None
    } else {
        Some((rest, ids))
    }
}

/// Why a wanted controller could not be resolved to a port to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortMiss {
    /// No port resembles it: unplugged, or not visible yet.  The lookup is
    /// repeated against the **current** list, so it comes back by itself.
    Absent {
        /// A port of the same ALSA client under another port name, when there is
        /// one: what the message points the user at.
        nearest: Option<String>,
    },
    /// Several ports are equally plausible.  Opening one of them would silently
    /// drive the wrong controller, so nothing is opened until the user picks.
    Ambiguous(Vec<String>),
}

impl PortMiss {
    /// One honest sentence (status bar, log, open error): what was wanted, what
    /// was found instead, and what the user can do about it.
    pub fn reason(&self, wanted: &str) -> String {
        let wanted = port_identity(wanted);
        match self {
            PortMiss::Ambiguous(candidates) => {
                let listed: Vec<String> =
                    candidates.iter().map(|name| format!("{name:?}")).collect();
                // Two ports that share the wanted identity are the same box
                // registered twice: saying so saves the user a useless dialog.
                let same_controller = candidates.iter().all(|name| wanted.same_port(name));
                format!(
                    "{} ports match {} - pick one in the MIDI port menu: {}{}",
                    candidates.len(),
                    wanted.describe(),
                    listed.join(", "),
                    if same_controller {
                        " (same controller, different ALSA client id)"
                    } else {
                        ""
                    },
                )
            }
            PortMiss::Absent {
                nearest: Some(nearest),
            } => format!(
                "no MIDI input named {}; found {} - same ALSA client, different port name",
                wanted.describe(),
                port_identity(nearest).describe(),
            ),
            PortMiss::Absent { nearest: None } => format!(
                "no MIDI input named {} - plug the controller in (the port list is read again \
                 every {} s)",
                wanted.describe(),
                RETRY_INTERVAL.as_secs(),
            ),
        }
    }
}

/// Resolve `wanted` against the ports the system offers **right now**.
pub fn resolve_port(names: &[String], wanted: &str) -> Result<String, PortMiss> {
    resolve_index(names, wanted).map(|index| names[index].clone())
}

/// [`resolve_port`], as an index into `names` — `MidiPort::open` needs the
/// `midir` port object at that position, and must not run a second, possibly
/// different, search of its own.
///
/// This is **the** comparison rule of the whole MIDI port code: [`choose_port`],
/// [`MidiRuntime::attempt`] and `MidiPort::open` all go through it, so the list
/// the picker shows, the identity the config stores and the port the retry loop
/// waits for can never drift apart.  The cascade:
///
/// 1. the **exact** name — nothing moved: one comparison, no guessing;
/// 2. the same **identity** — the ALSA client id changed (reboot, or the
///    controller was unplugged and plugged back);
/// 3. a case-insensitive **substring** match on the identity (a firmware that now
///    says `MIDI 1 (1)`…) — **only if it designates exactly one port**;
/// 4. several candidates → [`PortMiss::Ambiguous`], never the first one silently
///    (grabbing a random synth would be worse than letting the user pick);
/// 5. nothing → [`PortMiss::Absent`], and the caller keeps waiting.
pub fn resolve_index(names: &[String], wanted: &str) -> Result<usize, PortMiss> {
    let wanted = port_identity(wanted);
    if wanted.full.is_empty() {
        return Err(PortMiss::Absent { nearest: None });
    }
    // 1. Exact: the common case (nothing was re-plugged since the last save).
    if let Some(index) = names
        .iter()
        .position(|name| port_identity(name).full == wanted.full)
    {
        return Ok(index);
    }
    // 2. Same identity: the controller came back under another client id.
    let same: Vec<usize> = names
        .iter()
        .enumerate()
        .filter(|(_, name)| {
            let other = port_identity(name);
            !other.identity.is_empty() && other.identity == wanted.identity
        })
        .map(|(index, _)| index)
        .collect();
    match same.len() {
        1 => return Ok(same[0]),
        0 => {}
        _ => return Err(PortMiss::Ambiguous(pick(names, &same))),
    }
    // 3. Loose, and only when it designates exactly one port.
    let lower = wanted.identity.to_lowercase();
    let loose: Vec<usize> = names
        .iter()
        .enumerate()
        .filter(|(_, name)| {
            let other = port_identity(name).identity.to_lowercase();
            !other.is_empty() && other.contains(&lower)
        })
        .map(|(index, _)| index)
        .collect();
    match loose.len() {
        1 => Ok(loose[0]),
        0 => Err(PortMiss::Absent {
            nearest: nearest_port(names, &wanted.identity),
        }),
        _ => Err(PortMiss::Ambiguous(pick(names, &loose))),
    }
}

fn pick(names: &[String], indices: &[usize]) -> Vec<String> {
    indices.iter().map(|&index| names[index].clone()).collect()
}

/// A port of the same ALSA **client** under another port name (`MIDI Mix:MIDI Mix
/// MIDI 2` when `MIDI Mix:MIDI Mix MIDI 1` is wanted): the one hint worth printing
/// when nothing matches at all, because it tells a user whose controller has two
/// ports which one they selected.
fn nearest_port(names: &[String], wanted_identity: &str) -> Option<String> {
    fn client(identity: &str) -> String {
        identity
            .split(':')
            .next()
            .unwrap_or(identity)
            .trim()
            .to_lowercase()
    }
    let wanted = client(wanted_identity);
    if wanted.is_empty() {
        return None;
    }
    names
        .iter()
        .find(|name| {
            let other = port_identity(name);
            !other.identity.is_empty() && client(&other.identity) == wanted
        })
        .cloned()
}

/// Is this **exact** port (client id included) in the list?
///
/// Deliberately exact, unlike [`resolve_port`]: the open connection is bound to
/// one ALSA client, so a controller re-announced under a new client id means the
/// connection is dead and has to be re-opened — which is what [`resolve_port`]
/// then does, two seconds later, with the new name.
pub fn port_present(names: &[String], full: &str) -> bool {
    let wanted = port_identity(full);
    names.iter().any(|name| port_identity(name).full == wanted.full)
}

/// Pick the port to listen to out of the ones the system offers.
///
/// * `configured` set → that controller **if it is currently present**, resolved
///   by [`resolve_port`] (so the ALSA client id may have changed since it was
///   stored), else nothing — a configured controller that is unplugged must not be
///   silently replaced by another device, and the retry loop keeps looking for it;
/// * `configured` unset → the AKAI MIDI Mix (or anything named `… mix …`),
///   then the only port if the system has exactly one, else nothing (grabbing an
///   arbitrary synth would be worse than letting the user pick).
///
/// The Qt UI auto-opened the first port whose name contained `mix`, else the
/// first port at all (`_init_midi`); the last rule is deliberately *not*
/// reproduced — with two ports that silently picks the wrong one.
pub fn choose_port(names: &[String], configured: Option<&str>) -> Option<String> {
    match configured {
        Some(wanted) => resolve_port(names, wanted).ok(),
        None => {
            let lower: Vec<String> = names.iter().map(|name| name.to_lowercase()).collect();
            names
                .iter()
                .zip(&lower)
                .find(|(_, lower)| lower.contains("midi mix"))
                .or_else(|| names.iter().zip(&lower).find(|(_, lower)| lower.contains("mix")))
                .map(|(name, _)| name.clone())
                .or_else(|| match names {
                    [only] => Some(only.clone()),
                    _ => None,
                })
        }
    }
}

/// Connection state of the controller.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PortState {
    /// Nothing open: no controller selected, or the port is being (re)opened.
    #[default]
    Closed,
    /// A controller answers.
    Open,
    /// The last attempt failed (the reason is what the status notice shows).
    Failed(String),
}

/// The pure reconnection policy: *which* port to open, and *when* to try again.
///
/// The device itself lives in the shell (it needs `midir`); this type owns the
/// decisions so they can be tested with an injected [`Instant`] — no hardware,
/// no sleeping:
///
/// ```ignore
/// let ports = vec!["MIDI Mix:MIDI Mix MIDI 1 28:0".to_string()]; // re-plugged
/// let mut runtime = MidiRuntime::new(Some("MIDI Mix:MIDI Mix MIDI 1 24:0".into()));
/// assert_eq!(runtime.attempt(&ports, t0), PortAttempt::Open(ports[0].clone()));
/// runtime.on_failed("busy");
/// assert_eq!(runtime.attempt(&ports, t0 + Duration::from_millis(500)), PortAttempt::Nothing);
/// assert!(matches!(runtime.attempt(&ports, t0 + RETRY_INTERVAL), PortAttempt::Open(_)));
/// ```
///
/// What it keeps is the **identity** of the controller ([`PortIdentity`]), never
/// the full ALSA name: that is what makes the retry meaningful, because the name
/// with the client id in it is the one thing that cannot come back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MidiRuntime {
    desired: Option<PortIdentity>,
    state: PortState,
    last_attempt: Option<Instant>,
    /// The full ALSA name the last resolution produced (what is open now).
    resolved: Option<String>,
    /// Why the last resolution designated nothing.
    miss: Option<PortMiss>,
}

impl MidiRuntime {
    pub fn new(desired: Option<String>) -> Self {
        Self {
            desired: Self::wanted(desired),
            ..Self::default()
        }
    }

    /// The configured name as an identity (`None` for "MIDI off").
    fn wanted(desired: Option<String>) -> Option<PortIdentity> {
        desired
            .map(|name| port_identity(&name))
            .filter(|identity| !identity.identity.is_empty())
    }

    /// The port the user (or the auto-selection) wants, `None` = MIDI off.
    ///
    /// This is the string that was asked for, full name **or** identity.
    pub fn desired(&self) -> Option<&str> {
        self.desired.as_ref().map(|wanted| wanted.full.as_str())
    }

    /// The stable part of [`Self::desired`] — what the status notice names, and
    /// what the config stores.
    pub fn desired_identity(&self) -> Option<&str> {
        self.desired.as_ref().map(|wanted| wanted.identity.as_str())
    }

    /// Ask for another port (or none).  Returns `true` when that is a change, so
    /// the caller can drop the open connection and log it once.
    ///
    /// Compared by **identity**: re-selecting the same controller whose ALSA
    /// client id happens to have changed is not a change.
    pub fn set_desired(&mut self, desired: Option<String>) -> bool {
        let wanted = Self::wanted(desired);
        let same = match (&self.desired, &wanted) {
            (None, None) => true,
            (Some(current), Some(next)) => current.same_port(&next.full),
            _ => false,
        };
        if same {
            // Same controller, maybe announced under a new client id: keep the
            // connection, only refresh the hint.
            if wanted.is_some() {
                self.desired = wanted;
            }
            return false;
        }
        self.desired = wanted;
        self.state = PortState::Closed;
        self.last_attempt = None;
        self.resolved = None;
        self.miss = None;
        true
    }

    pub fn state(&self) -> &PortState {
        &self.state
    }

    pub fn is_open(&self) -> bool {
        self.state == PortState::Open
    }

    /// When the port was last (re)tried — the caller can log a retry budget, and
    /// a test can assert that an open port is not hammered.
    pub fn last_attempt(&self) -> Option<Instant> {
        self.last_attempt
    }

    /// Why the last attempt failed / why the port was lost.
    pub fn last_error(&self) -> Option<&str> {
        match &self.state {
            PortState::Failed(reason) => Some(reason.as_str()),
            _ => None,
        }
    }

    /// The full ALSA name that was opened (current client id included).
    pub fn resolved(&self) -> Option<&str> {
        self.resolved.as_deref()
    }

    /// Resolve the wanted controller against the **list as it is now**, and say
    /// what the shell must do.  Records the attempt so the next call waits
    /// [`RETRY_INTERVAL`].
    ///
    /// Resolution happens against the live list — not once at startup — which is
    /// the whole fix: a controller that comes back under another ALSA client id is
    /// found again, and an explicit choice that points at a name which no longer
    /// exists is retried as a *lookup*, never as a doomed `open`.
    pub fn attempt(&mut self, ports: &[String], now: Instant) -> PortAttempt {
        let Some(wanted) = self.desired.clone() else {
            return PortAttempt::Nothing;
        };
        if self.is_open() {
            return PortAttempt::Nothing;
        }
        if let Some(previous) = self.last_attempt {
            if now.saturating_duration_since(previous) < RETRY_INTERVAL {
                return PortAttempt::Nothing;
            }
        }
        self.last_attempt = Some(now);
        match resolve_port(ports, &wanted.full) {
            Ok(name) => {
                self.resolved = Some(name.clone());
                self.miss = None;
                PortAttempt::Open(name)
            }
            Err(miss) => {
                self.resolved = None;
                self.miss = Some(miss.clone());
                PortAttempt::Missed(miss)
            }
        }
    }

    /// The port opened: the controller answers.
    pub fn on_opened(&mut self, name: &str) {
        let wanted = self
            .desired
            .as_ref()
            .is_some_and(|wanted| wanted.same_port(name));
        let resolved = self.resolved.as_deref() == Some(name.trim());
        if wanted || resolved {
            self.resolved = Some(name.trim().to_string());
            self.miss = None;
            self.state = PortState::Open;
        }
    }

    /// The attempt failed (the port vanished between the probe and the open).
    pub fn on_failed(&mut self, reason: impl Into<String>) {
        self.miss = None;
        self.state = PortState::Failed(reason.into());
    }

    /// The open port went away (unplugged): back to the retry loop, without
    /// forgetting which controller we are waiting for.
    pub fn on_lost(&mut self, reason: impl Into<String>) {
        self.resolved = None;
        if self.desired.is_some() {
            self.state = PortState::Failed(reason.into());
        } else {
            self.state = PortState::Closed;
        }
    }

    /// What the status notice should say about the controller.
    ///
    /// Three cases, and they are not interchangeable:
    ///
    /// * **absent** — the controller is not plugged in; the lookup is repeated
    ///   against the live list, so it *will* come back by itself;
    /// * **ambiguous** — several ports answer to that identity; no amount of
    ///   retrying can decide, the user must pick one.
    /// * **failed** — the port was there and refused to open (ALSA error).
    ///
    /// Only the first and the last promise a retry, because only they can be
    /// satisfied without the user (the old line said "retrying every 2 s" even
    /// when it re-opened a name that could not exist any more).
    pub fn status_line(&self) -> Option<String> {
        let Some(wanted) = self.desired.as_ref() else {
            return match &self.state {
                PortState::Failed(reason) => Some(format!("MIDI: {reason}")),
                _ => None,
            };
        };
        match (&self.state, &self.miss) {
            (PortState::Open, _) => Some(format!(
                "MIDI: {}",
                self.resolved.as_deref().unwrap_or(wanted.full.as_str())
            )),
            (_, Some(PortMiss::Ambiguous(candidates))) => Some(format!(
                "MIDI: {} ports match {:?} - pick one in the MIDI port menu",
                candidates.len(),
                wanted.identity
            )),
            (_, Some(PortMiss::Absent { nearest })) => Some(match nearest {
                Some(nearest) => format!(
                    "MIDI: {:?} absent - found {:?} instead (same ALSA client, different port \
                     name)",
                    wanted.identity,
                    port_identity(nearest).identity
                ),
                None => format!(
                    "MIDI: {:?} absent - plug the controller in (looking for it every {} s)",
                    wanted.identity,
                    RETRY_INTERVAL.as_secs()
                ),
            }),
            (PortState::Failed(reason), _) => Some(format!(
                "MIDI: {:?} unavailable ({reason}) - retrying",
                wanted.identity
            )),
            (PortState::Closed, _) => None,
        }
    }
}

/// What [`MidiRuntime::attempt`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortAttempt {
    /// Open this port now — the full ALSA name, current client id included.
    Open(String),
    /// Nothing to do: MIDI is off, the port is already open, or the retry floor
    /// ([`RETRY_INTERVAL`]) has not elapsed yet.
    Nothing,
    /// Nothing can be opened: the controller is not in the list, or too many ports
    /// answer to its identity.  [`PortMiss`] says which, and what to tell the user.
    Missed(PortMiss),
}

// ---------------------------------------------------------------------------
// Device I/O — feature `midi`
// ---------------------------------------------------------------------------

#[cfg(feature = "midi")]
pub use port::{MidiEvent, MidiPort, MidiVirtualSource, Ports};

#[cfg(feature = "midi")]
mod port {
    //! `midir` backend: one input port for the messages, one output port for the
    //! LEDs.
    //!
    //! # Known limits (documented, not hidden)
    //!
    //! * a controller that only exposes a combined port is opened twice (input
    //!   and output on the same name) — `midir` supports it, but two clients on
    //!   one ALSA raw port depend on the driver;
    //! * ports are matched by **name**: the sequencer's client id is stripped
    //!   ([`port_identity`](super::port_identity)) so a reboot or a re-plug is
    //!   survived, but a box that renames itself beyond that must be re-selected
    //!   (the UI lists the names it sees);
    //! * no hot-plug watch: the port list is read when the UI asks (the app
    //!   re-opens on demand), because `midir` cannot notify a closed port.

    use super::{MidiMessage, MidiTarget};
    use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

    /// What the UI receives from the MIDI thread.
    #[derive(Debug, Clone, PartialEq)]
    pub enum MidiEvent {
        Message(MidiMessage),
        /// A port was opened (`port name`).
        Opened(String),
        /// The port disappeared or could not be opened.
        Error(String),
    }

    /// Handle to the MIDI thread: messages in, LED bytes out.
    pub struct MidiPort {
        events: Receiver<MidiEvent>,
        outbox: Sender<Vec<u8>>,
        name: String,
        connection: Option<midir::MidiInputConnection<()>>,
        output: Option<midir::MidiOutputConnection>,
        events_tx: Sender<MidiEvent>,
    }

    impl std::fmt::Debug for MidiPort {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MidiPort")
                .field("port", &self.name)
                .field("output", &self.output.is_some())
                .finish()
        }
    }

    /// Every port the system offers, both directions.
    ///
    /// A controller usually exposes the same name twice (an input and an output
    /// on the same ALSA client); listing both is what makes `--midi-list`
    /// answerable for the LED path too.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct Ports {
        pub inputs: Vec<String>,
        pub outputs: Vec<String>,
    }

    impl Ports {
        pub fn is_empty(&self) -> bool {
            self.inputs.is_empty() && self.outputs.is_empty()
        }
    }

    impl MidiPort {
        /// Names of every MIDI input the system offers.
        pub fn input_names() -> Result<Vec<String>, String> {
            Ok(Self::ports()?.inputs)
        }

        /// Names of every MIDI output the system offers.
        pub fn output_names() -> Result<Vec<String>, String> {
            Ok(Self::ports()?.outputs)
        }

        /// Both directions in one query (what `--midi-list` prints).
        ///
        /// `midir` has no client that lists **both** directions (`MidiInput` and
        /// `MidiOutput` each open their own ALSA client), so this is two
        /// short-lived clients per call — which is why the shell only calls it
        /// every [`RETRY_INTERVAL`](super::RETRY_INTERVAL) and never per frame.
        pub fn ports() -> Result<Ports, String> {
            let input = midir::MidiInput::new("holaf-mix-query-in")
                .map_err(|err| describe_alsa_error(&err.to_string()))?;
            let inputs = input
                .ports()
                .iter()
                .filter_map(|port| input.port_name(port).ok())
                .collect();
            let output = midir::MidiOutput::new("holaf-mix-query-out")
                .map_err(|err| describe_alsa_error(&err.to_string()))?;
            let outputs = output
                .ports()
                .iter()
                .filter_map(|port| output.port_name(port).ok())
                .collect();
            Ok(Ports { inputs, outputs })
        }

        /// Open `name` for input and output and start forwarding.
        pub fn open(name: &str) -> Result<Self, String> {
            Self::open_with_wake(name, None)
        }

        /// [`Self::open`], plus a `wake` — usually the `egui::Context` of the
        /// window.
        ///
        /// `name` may be the full ALSA name (`"… 24:0"`) **or** an identity
        /// (`"MIDI Mix:MIDI Mix MIDI 1"`): it is resolved against what the system
        /// announces right now by [`resolve_index`](super::resolve_index), the same
        /// cascade the retry loop and the picker use, so a controller that came back
        /// under another client id still opens — and nothing here repeats that
        /// search with a comparison of its own.
        ///
        /// The reader thread calls `wake.request_repaint()` as soon as a message
        /// arrives, so the UI paints **at the speed of the controller** instead of
        /// on the next vumeter tick (40 ms).  That is the whole difference between
        /// a MIDI fader that feels like the mouse and one that arrives in visible
        /// steps; without it a knob sweep is only *seen* 25 times a second.
        /// `Context` is `Send + Sync + Clone`, and `request_repaint` only sets a
        /// flag in winit, so this is safe from `midir`'s thread.
        ///
        /// The callback runs on `midir`'s own thread; it only pushes into a
        /// channel, so no lock is taken on the audio/UI path.
        pub fn open_with_wake(name: &str, wake: Option<egui::Context>) -> Result<Self, String> {
            let input = midir::MidiInput::new("holaf-mix-in")
                .map_err(|err| describe_alsa_error(&err.to_string()))?;
            let output = midir::MidiOutput::new("holaf-mix-out").map_err(|err| err.to_string())?;
            // Resolve through the *same* cascade as the retry loop: an identity, or a
            // name whose client id has changed, both lead to the port announced
            // today.  `unwrap_or_default` keeps the names aligned with the handles
            // (an unreadable name simply matches nothing).
            let in_ports = input.ports();
            let in_names: Vec<String> = in_ports
                .iter()
                .map(|port| input.port_name(port).unwrap_or_default())
                .collect();
            let index = super::resolve_index(&in_names, name).map_err(|miss| miss.reason(name))?;
            let full = in_names[index].clone();
            let input_port = in_ports
                .into_iter()
                .nth(index)
                .expect("the index was resolved against this very list");
            // The LED side is optional (a controller may be input-only): resolved
            // loosely, and dropped silently when the box has no output.
            let out_ports = output.ports();
            let out_names: Vec<String> = out_ports
                .iter()
                .map(|port| output.port_name(port).unwrap_or_default())
                .collect();
            let output_port = super::resolve_index(&out_names, &full)
                .ok()
                .and_then(|index| out_ports.into_iter().nth(index));

            let (events_tx, events) = mpsc::channel();
            let (outbox, outbox_rx) = mpsc::channel::<Vec<u8>>();
            let callback_tx = events_tx.clone();
            let connection = input
                .connect(
                    &input_port,
                    "holaf-mix-read",
                    move |_stamp, bytes, _| {
                        if let Some(message) = MidiMessage::parse(bytes) {
                            let _ = callback_tx.send(MidiEvent::Message(message));
                            // Wake the UI thread *now*: the message is applied on
                            // the next frame, so scheduling one immediately is
                            // what keeps a knob as responsive as the mouse.
                            if let Some(ctx) = &wake {
                                ctx.request_repaint();
                            }
                        }
                    },
                    (),
                )
                .map_err(|err| describe_alsa_error(&err.to_string()))?;

            let mut output = match output_port {
                Some(port) => Some(
                    output
                        .connect(&port, "holaf-mix-led")
                        .map_err(|err| err.to_string())?,
                ),
                None => None,
            };

            // LED writes happen on their own thread: a controller that stops
            // draining must never block the UI.
            std::thread::Builder::new()
                .name("holaf-ui-midi-out".to_string())
                .spawn(move || {
                    while let Ok(bytes) = outbox_rx.recv() {
                        if let Some(output) = output.as_mut() {
                            if let Err(err) = output.send(&bytes) {
                                log::warn!("midi: LED write failed: {err}");
                            }
                        }
                    }
                })
                .expect("the MIDI output thread must start");

            // `full`, not `name`: what was opened is the port announced today, and
            // that is what the shell compares against the port list.
            let _ = events_tx.send(MidiEvent::Opened(full.clone()));
            Ok(Self {
                events,
                outbox,
                name: full,
                connection: Some(connection),
                output: None,
                events_tx,
            })
        }

        pub fn name(&self) -> &str {
            &self.name
        }

        /// Drain what arrived since the last call (non-blocking).
        pub fn drain(&self) -> Vec<MidiEvent> {
            let mut events = Vec::new();
            loop {
                match self.events.try_recv() {
                    Ok(event) => events.push(event),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => break,
                }
            }
            events
        }

        /// Queue one message for the controller (the LED feedback).
        pub fn send(&self, message: MidiMessage) {
            match self.outbox.send(message.to_bytes()) {
                Ok(()) => {}
                Err(err) => log::warn!("midi: cannot queue the LED message: {err}"),
            }
        }

        /// Which targets this port has a mapping for (informational).
        pub fn targets() -> [MidiTarget; 3] {
            MidiTarget::ALL
        }
    }

    /// A **virtual** controller: a MIDI source this process creates, which other
    /// clients (and [`MidiPort`]) see exactly like a hardware one.
    ///
    /// It is what `snd-virmidi` does in the kernel, done in userspace with
    /// `midir::os::unix::VirtualOutput`.  Two uses: the live test drives the whole
    /// device path without a MIDI Mix on the desk, and a user with no controller
    /// can try `--midi <name>` against it.
    pub struct MidiVirtualSource {
        connection: midir::MidiOutputConnection,
        /// The ALSA name other clients see (`client:port 128:0`), not the short
        /// name we asked for: this is what [`MidiPort::open`] needs.
        alsa_name: String,
    }

    impl std::fmt::Debug for MidiVirtualSource {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MidiVirtualSource")
                .field("alsa_name", &self.alsa_name)
                .finish()
        }
    }

    impl MidiVirtualSource {
        /// Create the source and resolve the ALSA name other clients will see.
        #[cfg(unix)]
        pub fn create(short_name: &str) -> Result<Self, String> {
            use midir::os::unix::VirtualOutput;

            let output = midir::MidiOutput::new("holaf-mix-virtual")
                .map_err(|err| describe_alsa_error(&err.to_string()))?;
            let connection = output
                .create_virtual(short_name)
                .map_err(|err| describe_alsa_error(&format!("create_virtual: {err:?}")))?;
            // The ALSA port is registered synchronously, but the *name* it is
            // published under is chosen by the sequencer: look for it.
            let mut alsa_name = None;
            for _ in 0..10 {
                if let Ok(names) = MidiPort::input_names() {
                    alsa_name = names
                        .into_iter()
                        .find(|name| name.contains(short_name));
                    if alsa_name.is_some() {
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let alsa_name = alsa_name.ok_or_else(|| {
                format!("the virtual port {short_name:?} did not appear in the port list")
            })?;
            Ok(Self {
                connection,
                alsa_name,
            })
        }

        /// Not available on Windows: `midir` has no virtual ports there.
        #[cfg(not(unix))]
        pub fn create(short_name: &str) -> Result<Self, String> {
            Err(format!(
                "virtual MIDI ports are not supported on this platform ({short_name})"
            ))
        }

        /// The name [`MidiPort::open`] accepts.
        pub fn alsa_name(&self) -> &str {
            &self.alsa_name
        }

        /// Play one message, as a controller would.
        pub fn send(&mut self, message: MidiMessage) -> Result<(), String> {
            self.connection
                .send(&message.to_bytes())
                .map_err(|err| err.to_string())
        }

        /// Play raw bytes (clock, sysex: what the parser must ignore).
        pub fn send_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.connection.send(bytes).map_err(|err| err.to_string())
        }
    }

    /// Turn the raw ALSA failure into something a user can act on.
    ///
    /// The two real cases are a machine without an ALSA sequencer (a container,
    /// a kernel without `snd-seq`: `midir` then says `MidiInput::new() failed`,
    /// which explains nothing) and a missing permission on `/dev/snd/seq`.
    fn describe_alsa_error(raw: &str) -> String {
        let lower = raw.to_lowercase();
        if lower.contains("permission") || lower.contains("denied") {
            return format!(
                "{raw} (is the user in the `audio` group, or does /dev/snd/seq allow it?)"
            );
        }
        if lower.contains("seq")
            || lower.contains("no such file")
            || lower.contains("device or resource busy")
            || lower.contains("failed")
            // midir's own wording when ALSA cannot initialise (`/dev/snd/seq`
            // missing, or the kernel has no `snd-seq`).
            || lower.contains("could not be initialized")
            || lower.contains("midi support")
        {
            return format!(
                "{raw} (no ALSA sequencer: /dev/snd/seq is missing - load the `snd-seq` module, \
                 or run outside a container without /dev/snd)"
            );
        }
        raw.to_string()
    }

    impl Drop for MidiPort {
        fn drop(&mut self) {
            if let Some(connection) = self.connection.take() {
                connection.close();
            }
            self.output = None;
            let _ = self
                .events_tx
                .send(MidiEvent::Error("port closed".to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use holaf_core::model::StripType;

    fn strip(uid: &str) -> Strip {
        Strip::with_uid(uid, uid.to_uppercase(), StripType::Input)
    }

    fn map() -> MidiMap {
        MidiMap::new([
            ("in-mic", MidiTarget::Volume, Binding::control(0, 61)),
            ("in-mic", MidiTarget::Mute, Binding::note(0, 24)),
            ("in-mic", MidiTarget::Mono, Binding::note(0, 22)),
            ("out-hp", MidiTarget::Volume, Binding::control(1, 62)),
        ])
    }

    #[test]
    fn messages_are_parsed_from_raw_bytes() {
        assert_eq!(
            MidiMessage::parse(&[0xB0, 61, 100]),
            Some(MidiMessage::Control {
                channel: 0,
                control: 61,
                value: 100
            })
        );
        assert_eq!(
            MidiMessage::parse(&[0x91, 24, 127]),
            Some(MidiMessage::Note {
                channel: 1,
                note: 24,
                velocity: 127
            })
        );
        // A `note_on` with velocity 0 is the release of a button.
        assert_eq!(
            MidiMessage::parse(&[0x90, 24, 0]),
            Some(MidiMessage::Note {
                channel: 0,
                note: 24,
                velocity: 0
            })
        );
        // …and an explicit note off is the same thing.
        assert_eq!(
            MidiMessage::parse(&[0x80, 24, 64]),
            Some(MidiMessage::Note {
                channel: 0,
                note: 24,
                velocity: 0
            })
        );
        // Clock/active-sensing/program-change/sysex/short buffers are ignored.
        for bytes in [
            vec![0xF8],
            vec![0xFE, 0, 0],
            vec![0xC0, 1, 0],
            vec![0xF0, 1, 2, 3],
            vec![0xB0, 61],
            vec![61, 1, 2],
        ] {
            assert_eq!(MidiMessage::parse(&bytes), None, "{bytes:?}");
        }
        // The bytes round-trip (that is the LED path).
        let message = MidiMessage::Note {
            channel: 3,
            note: 24,
            velocity: 127,
        };
        assert_eq!(MidiMessage::parse(&message.to_bytes()), Some(message));
    }

    #[test]
    fn a_control_change_drives_the_volume_with_the_qt_law() {
        let map = map();
        let strips = [strip("in-mic"), strip("out-hp")];
        let outcome = decode(
            &map,
            MidiMessage::Control {
                channel: 0,
                control: 61,
                value: 64,
            },
            None,
            &strips,
        );
        match outcome {
            MidiOutcome::Action(UiAction::Volume { uid, volume }) => {
                assert_eq!(uid, "in-mic");
                assert!((volume - 64.0 / 127.0).abs() < 1e-6, "{volume}");
            }
            other => panic!("{other:?}"),
        }
        // 0 and 127 are the endpoints.
        assert_eq!(cc_to_volume(0), 0.0);
        assert_eq!(cc_to_volume(127), 1.0);
        // A message on another channel or another CC is not ours.
        assert_eq!(
            map.lookup(MidiMessage::Control {
                channel: 1,
                control: 61,
                value: 10
            }),
            None
        );
        assert_eq!(
            map.lookup(MidiMessage::Control {
                channel: 1,
                control: 62,
                value: 10
            }),
            Some(("out-hp", MidiTarget::Volume))
        );
    }

    /// A knob burst must be **lossless**: the model follows every message and
    /// the last one always wins.  The engine side coalesces (25 Hz, last value
    /// wins); dropping messages here is what used to make a MIDI sweep arrive
    /// short of where the knob stopped, and in visible steps.
    #[test]
    fn a_knob_burst_is_applied_in_full_and_the_last_value_wins() {
        let map = map();
        let strips = [strip("in-mic")];
        let control = |value| MidiMessage::Control {
            channel: 0,
            control: 61,
            value,
        };
        let mut volumes = Vec::new();
        for value in (10..=100).step_by(5) {
            match decode(&map, control(value), None, &strips) {
                MidiOutcome::Action(UiAction::Volume { uid, volume }) => {
                    assert_eq!(uid, "in-mic");
                    volumes.push(volume);
                }
                other => panic!("a burst message was dropped: {other:?}"),
            }
        }
        assert_eq!(volumes.len(), 19, "every message is applied");
        assert_eq!(*volumes.last().unwrap(), cc_to_volume(100));
        // Monotonic here because the CC values are: the fader does not jump
        // backwards between two messages of one gesture.
        assert!(volumes.windows(2).all(|pair| pair[1] > pair[0]));
    }

    #[test]
    fn a_button_toggles_on_press_and_ignores_the_release() {
        let map = map();
        let strips = [strip("in-mic")];
        let press = MidiMessage::Note {
            channel: 0,
            note: 24,
            velocity: 127,
        };
        assert_eq!(
            decode(&map, press, None, &strips),
            MidiOutcome::Action(UiAction::Mute {
                uid: "in-mic".to_string(),
                mute: true
            })
        );
        // The release must not toggle back.
        let release = MidiMessage::Note {
            channel: 0,
            note: 24,
            velocity: 0,
        };
        assert_eq!(decode(&map, release, None, &strips), MidiOutcome::Ignored);
        // MONO likewise, and the toggle reads the current model state.
        let mut mono = strip("in-mic");
        mono.is_mono = true;
        assert_eq!(
            decode(
                &map,
                MidiMessage::Note {
                    channel: 0,
                    note: 22,
                    velocity: 1
                },
                None,
                &[mono]
            ),
            MidiOutcome::Action(UiAction::Mono {
                uid: "in-mic".to_string(),
                mono: false
            })
        );
    }

    #[test]
    fn learning_captures_the_first_bindable_message() {
        let map = map();
        let strips = [strip("in-mic")];
        // Nothing mapped on CC 5: ignored without learn mode.
        assert_eq!(
            decode(
                &map,
                MidiMessage::Control {
                    channel: 0,
                    control: 5,
                    value: 100
                },
                None,
                &strips,
            ),
            MidiOutcome::Ignored
        );
        // In learn mode, the first message defines the mapping — and it is
        // learned *instead of* being performed.
        assert_eq!(
            decode(
                &map,
                MidiMessage::Control {
                    channel: 2,
                    control: 5,
                    value: 100
                },
                Some(("in-mic", MidiTarget::Mute)),
                &strips,
            ),
            MidiOutcome::Learned {
                uid: "in-mic".to_string(),
                target: MidiTarget::Mute,
                binding: Binding::control(2, 5)
            }
        );
        // A note is learned as a `note_on` binding (both note shapes).
        assert_eq!(
            decode(
                &map,
                MidiMessage::Note {
                    channel: 0,
                    note: 99,
                    velocity: 0
                },
                Some(("in-mic", MidiTarget::Volume)),
                &strips,
            ),
            MidiOutcome::Learned {
                uid: "in-mic".to_string(),
                target: MidiTarget::Volume,
                binding: Binding::note(0, 99)
            }
        );
    }

    #[test]
    fn bindings_round_trip_through_the_python_json_shape() {
        let binding = Binding::control(0, 61);
        let json = binding.to_json();
        assert_eq!(json["type"], "control_change");
        assert_eq!(json["channel"], 0);
        assert_eq!(json["control"], 61);
        assert_eq!(Binding::from_json(&json), Some(binding));
        let note = Binding::note(1, 24);
        let json = note.to_json();
        assert_eq!(json["type"], "note_on");
        assert_eq!(json["note"], 24);
        assert_eq!(Binding::from_json(&json), Some(note));
        // A malformed mapping is dropped rather than swallowing messages.
        for bad in [
            serde_json::json!({"type": "control_change", "channel": 0}),
            serde_json::json!({"type": "note_on", "channel": 0, "control": 3}),
            serde_json::json!({"type": "pitchwheel", "channel": 0, "control": 3}),
            serde_json::json!({"type": "control_change", "channel": 20, "control": 3}),
            serde_json::json!(null),
        ] {
            assert_eq!(Binding::from_json(&bad), None, "{bad}");
        }
    }

    #[test]
    fn the_led_feedback_uses_the_binding_shape() {
        // A note button lights with velocity 127 and clears with 0.
        assert_eq!(
            feedback(Binding::note(0, 24), true),
            MidiMessage::Note {
                channel: 0,
                note: 24,
                velocity: 127
            }
        );
        assert_eq!(
            feedback(Binding::note(0, 24), false),
            MidiMessage::Note {
                channel: 0,
                note: 24,
                velocity: 0
            }
        );
        // A CC button uses the CC value.
        assert_eq!(
            feedback(Binding::control(1, 5), true),
            MidiMessage::Control {
                channel: 1,
                control: 5,
                value: 127
            }
        );
        // The button states of every strip are mirrored in one pass.
        let mut muted = strip("in-mic");
        muted.mute = true;
        let strips = [muted, strip("out-hp")];
        let bindings = HashMap::from([
            (
                "in-mic".to_string(),
                vec![
                    (MidiTarget::Mute, Binding::note(0, 24)),
                    (MidiTarget::Mono, Binding::note(0, 22)),
                    (MidiTarget::Volume, Binding::control(0, 61)),
                ],
            ),
            (
                "out-hp".to_string(),
                vec![(MidiTarget::Mute, Binding::note(1, 10))],
            ),
        ]);
        let messages = button_feedback(&strips, &bindings);
        // Mute (on) + mono (off) for in-mic, mute (off) for out-hp.  The volume
        // mapping is a knob: it has no LED.
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert!(messages.contains(&MidiMessage::Note {
            channel: 0,
            note: 24,
            velocity: 127
        }));
        assert!(messages.contains(&MidiMessage::Note {
            channel: 0,
            note: 22,
            velocity: 0
        }));
        assert!(messages.contains(&MidiMessage::Note {
            channel: 1,
            note: 10,
            velocity: 0
        }));
    }

    #[test]
    fn the_table_is_keyed_by_type_channel_and_identifier() {
        let map = map();
        assert_eq!(map.len(), 4);
        assert!(!map.is_empty());
        // Same CC on another channel is a different key.
        assert_eq!(
            map.lookup(MidiMessage::Control {
                channel: 0,
                control: 62,
                value: 0
            }),
            None
        );
        // A CC key and a note key never collide, even with the same number.
        let colliding = MidiMap::new([
            ("a", MidiTarget::Volume, Binding::control(0, 7)),
            ("b", MidiTarget::Mute, Binding::note(0, 7)),
        ]);
        assert_eq!(
            colliding.lookup(MidiMessage::Control {
                channel: 0,
                control: 7,
                value: 1
            }),
            Some(("a", MidiTarget::Volume))
        );
        assert_eq!(
            colliding.lookup(MidiMessage::Note {
                channel: 0,
                note: 7,
                velocity: 1
            }),
            Some(("b", MidiTarget::Mute))
        );
        // From strips + config entries (the UI's rebuild).
        let strips = [strip("in-mic"), strip("out-hp")];
        let bindings = HashMap::from([(
            "in-mic".to_string(),
            vec![(MidiTarget::Volume, Binding::control(0, 61))],
        )]);
        let map = MidiMap::from_strips(&strips, &bindings);
        assert_eq!(map.len(), 1);
        assert_eq!(MidiTarget::Volume.config_key(), "midi_volume");
        assert_eq!(
            MidiTarget::from_config_key("midi_mono"),
            Some(MidiTarget::Mono)
        );
    }

    #[test]
    fn the_config_keys_and_names_match_the_python_side() {
        assert_eq!(MidiTarget::Volume.as_str(), "volume");
        assert_eq!(MidiTarget::Mute.config_key(), "midi_mute");
        assert_eq!(MessageKind::Note.as_config_str(), "note_on");
        assert_eq!(
            MessageKind::from_config_str("note_off"),
            Some(MessageKind::Note)
        );
        assert_eq!(MessageKind::from_config_str("clock"), None);
    }

    #[test]
    fn a_binding_shows_itself_the_way_a_controller_labels_it() {
        // What the MIDI button flashes after a learn, and what the status notice
        // says (`ch.` is 1-based: the file stores 0).
        assert_eq!(Binding::control(0, 19).short_label(), "CC 19");
        assert_eq!(Binding::note(0, 24).short_label(), "N 24");
        assert_eq!(Binding::control(4, 61).describe(), "CC 61 ch.5");
        assert_eq!(Binding::note(1, 3).describe(), "N 3 ch.2");
    }

    #[test]
    fn a_bare_number_mapping_is_understood_and_never_written() {
        // Neither side writes this shape, but a hand-edited config can hold one
        // (and the Qt UI crashes on it).  Channel 0 + the target's natural shape.
        let value = serde_json::json!(61);
        assert_eq!(
            Binding::from_legacy_number(MidiTarget::Volume, &value),
            Some(Binding::control(0, 61))
        );
        assert_eq!(
            Binding::from_legacy_number(MidiTarget::Mute, &value),
            Some(Binding::note(0, 61))
        );
        assert_eq!(
            Binding::from_legacy_number(MidiTarget::Mono, &value),
            Some(Binding::note(0, 61))
        );
        // Out of range / not a number: nothing to honour.
        for bad in [
            serde_json::json!(128),
            serde_json::json!(-1),
            serde_json::json!(61.5),
            serde_json::json!("61"),
            serde_json::json!(null),
            serde_json::json!({"control": 61}),
        ] {
            assert_eq!(
                Binding::from_legacy_number(MidiTarget::Volume, &bad),
                None,
                "{bad}"
            );
        }
        // The legacy *read* never changes the shape we write.
        assert_eq!(Binding::control(0, 61).to_json()["type"], "control_change");
    }

    #[test]
    fn the_port_is_chosen_like_a_controller_owner_expects() {
        let midimix = vec![
            "Midi Through:Midi Through Port-0 14:0".to_string(),
            "MIDI Mix:MIDI Mix MIDI 1 24:0".to_string(),
            "Some Synth:Synth MIDI 1 28:0".to_string(),
        ];
        // A configured port wins, and is matched exactly when nothing moved.
        assert_eq!(
            choose_port(&midimix, Some("Some Synth:Synth MIDI 1 28:0")),
            Some("Some Synth:Synth MIDI 1 28:0".to_string())
        );
        assert_eq!(
            choose_port(&midimix, Some("MIDI Mix:MIDI Mix MIDI 1 24:0")),
            Some("MIDI Mix:MIDI Mix MIDI 1 24:0".to_string())
        );
        // …and by identity when the ALSA client id changed (a reboot): the same
        // box, a different `24:0`.
        assert_eq!(
            choose_port(&midimix, Some("MIDI Mix:MIDI Mix MIDI 1 28:0")),
            Some("MIDI Mix:MIDI Mix MIDI 1 24:0".to_string())
        );
        // A configured port that is *absent* yields nothing: an unplugged
        // controller must not be replaced by another device behind the user's
        // back (the runtime keeps looking for its identity).
        assert_eq!(choose_port(&midimix, Some("Gone:Whatever 99:0")), None);
        // Nothing configured: the MIDI Mix is picked, like the Qt `"mix" in name`
        // rule.
        assert_eq!(
            choose_port(&midimix, None),
            Some("MIDI Mix:MIDI Mix MIDI 1 24:0".to_string())
        );
        // A single anonymous controller is used (there is no ambiguity), two are
        // not (the user picks).
        assert_eq!(
            choose_port(&["Keystation 49 MIDI 1".to_string()], None),
            Some("Keystation 49 MIDI 1".to_string())
        );
        assert_eq!(
            choose_port(
                &[
                    "Keystation 49 MIDI 1".to_string(),
                    "Nanokontrol MIDI 1".to_string()
                ],
                None
            ),
            None
        );
        assert_eq!(choose_port(&[], None), None);
        // The case-insensitive match (`midi mix` wins over a bare `mix`).
        let names = vec![
            "Remix Controller:Port 1".to_string(),
            "akai midi mix:port 2".to_string(),
        ];
        assert_eq!(choose_port(&names, None), Some("akai midi mix:port 2".to_string()));
    }

    /// The identity is the one thing about a port name a reboot does not change.
    #[test]
    fn a_port_name_is_split_into_the_part_that_survives_a_reboot() {
        let id = port_identity("MIDI Mix:MIDI Mix MIDI 1 24:0");
        assert_eq!(id.full, "MIDI Mix:MIDI Mix MIDI 1 24:0");
        assert_eq!(id.identity, "MIDI Mix:MIDI Mix MIDI 1");
        assert_eq!(id.ids.as_deref(), Some("24:0"));
        assert_eq!(
            id.describe(),
            "\"MIDI Mix:MIDI Mix MIDI 1 24:0\" (identity \"MIDI Mix:MIDI Mix MIDI 1\", \
             ALSA ids 24:0)"
        );
        // Whitespace is never part of a name, and only the ids are stripped.
        let padded = port_identity("  MIDI Mix:MIDI Mix MIDI 1  28:15  ");
        assert_eq!(padded.full, "MIDI Mix:MIDI Mix MIDI 1  28:15");
        assert_eq!(padded.identity, "MIDI Mix:MIDI Mix MIDI 1");
        // No suffix at all: the identity *is* the name.
        let bare = port_identity("Keystation 49 MIDI 1");
        assert_eq!(bare.identity, bare.full);
        assert_eq!(bare.ids, None);
        assert_eq!(bare.describe(), "\"Keystation 49 MIDI 1\"");
        // Anything that is not exactly `<digits>:<digits>` is part of the name.
        for raw in [
            "MIDI 24:",
            "MIDI a:0",
            "MIDI 24:0:1",
            "MIDI 24 : 0",
            "MIDI -1:0",
            "24:0",
            "",
        ] {
            let id = port_identity(raw);
            assert_eq!(id.identity, raw, "{raw:?}");
            assert_eq!(id.ids, None, "{raw:?}");
        }
    }

    /// The bug this whole cascade exists for: the config holds `24:0`, the box
    /// comes back as `28:0`, and an exact comparison leaves the controller mute for
    /// ever.
    #[test]
    fn the_same_controller_is_recognised_after_its_alsa_client_changed() {
        let stored = "MIDI Mix:MIDI Mix MIDI 1 24:0";
        let ports = vec![
            "Midi Through:Midi Through Port-0 14:0".to_string(),
            "MIDI Mix:MIDI Mix MIDI 1 28:0".to_string(),
        ];
        assert!(
            !ports.iter().any(|port| port == stored),
            "the old exact comparison is exactly what failed"
        );
        assert_eq!(resolve_port(&ports, stored).unwrap(), ports[1]);
        // The identity the config now stores resolves the same port.
        assert_eq!(
            resolve_port(&ports, "MIDI Mix:MIDI Mix MIDI 1").unwrap(),
            ports[1]
        );
        // …and the picker's own entry point goes through the same rule.
        assert_eq!(choose_port(&ports, Some(stored)), Some(ports[1].clone()));
        // A fresh name (no ids at all, as a virtual port may be) also matches by
        // identity.
        let fresh = vec!["Keystation 49 MIDI 1 20:0".to_string()];
        assert_eq!(resolve_port(&fresh, "Keystation 49 MIDI 1").unwrap(), fresh[0]);
    }

    #[test]
    fn a_port_that_is_really_gone_still_yields_nothing() {
        let ports = vec![
            "Midi Through:Midi Through Port-0 14:0".to_string(),
            "Keystation 49 MIDI 1 20:0".to_string(),
        ];
        let miss = resolve_port(&ports, "MIDI Mix:MIDI Mix MIDI 1 24:0").unwrap_err();
        assert_eq!(miss, PortMiss::Absent { nearest: None });
        assert_eq!(choose_port(&ports, Some("MIDI Mix:MIDI Mix MIDI 1 24:0")), None);
        // The message names the wanted port *and* what it would have accepted.
        let reason = miss.reason("MIDI Mix:MIDI Mix MIDI 1 24:0");
        assert!(reason.contains("MIDI Mix:MIDI Mix MIDI 1"), "{reason}");
        assert!(reason.contains("plug the controller in"), "{reason}");

        // The same ALSA client under another port name is *proposed*, not opened:
        // the user may simply have picked `MIDI 2` of the same box.
        let other_port = vec!["MIDI Mix:MIDI Mix MIDI 2 28:0".to_string()];
        let miss = resolve_port(&other_port, "MIDI Mix:MIDI Mix MIDI 1 24:0").unwrap_err();
        assert_eq!(
            miss,
            PortMiss::Absent {
                nearest: Some(other_port[0].clone())
            }
        );
        let reason = miss.reason("MIDI Mix:MIDI Mix MIDI 1 24:0");
        assert!(reason.contains("28:0"), "{reason}");
        assert!(reason.contains("same ALSA client"), "{reason}");
    }

    #[test]
    fn two_candidates_with_the_same_identity_are_ambiguous() {
        // Two keyboards of the same model (or one box registered twice): no rule
        // can tell which one the user meant.
        let ports = vec![
            "Keystation:Keystation 49 MIDI 1 20:0".to_string(),
            "Keystation:Keystation 49 MIDI 1 24:0".to_string(),
        ];
        let miss = resolve_port(&ports, "Keystation:Keystation 49 MIDI 1 28:0").unwrap_err();
        assert_eq!(miss, PortMiss::Ambiguous(ports.clone()));
        // Never the first one silently — the mix has no idea which faders moved.
        assert_eq!(choose_port(&ports, Some("Keystation:Keystation 49 MIDI 1")), None);
        let reason = miss.reason("Keystation:Keystation 49 MIDI 1 28:0");
        assert!(reason.contains("2 ports match"), "{reason}");
        assert!(reason.contains("same controller"), "{reason}");
        // The loose (case-insensitive) step is exclusive too.
        let renamed = vec![
            "Keystation 49 MIDI 1 (1) 20:0".to_string(),
            "Keystation 49 MIDI 1 (2) 21:0".to_string(),
        ];
        assert!(matches!(
            resolve_port(&renamed, "Keystation 49 MIDI 1 24:0"),
            Err(PortMiss::Ambiguous(candidates)) if candidates.len() == 2
        ));
    }

    #[test]
    fn a_renamed_port_with_a_suffix_still_matches() {
        // A firmware that appends `(1)`/`(2)` when the box has several modes: the
        // identity is a prefix of the announced name, so it matches while it is the
        // only candidate.
        let ports = vec!["MIDI Mix:MIDI Mix MIDI 1 (1) 28:0".to_string()];
        assert_eq!(
            resolve_port(&ports, "MIDI Mix:MIDI Mix MIDI 1 24:0").unwrap(),
            ports[0]
        );
        // Case is not a controller's business either.
        let lower = vec!["akai midi mix:port 2 30:0".to_string()];
        assert_eq!(
            resolve_port(&lower, "AKAI MIDI MIX:Port 2 24:0").unwrap(),
            lower[0]
        );
    }

    #[test]
    fn an_absent_controller_is_retried_every_two_seconds() {
        let start = Instant::now();
        let name = "MIDI Mix:MIDI Mix MIDI 1 24:0".to_string();
        let ports = vec![name.clone()];
        let mut runtime = MidiRuntime::new(Some(name.clone()));
        assert_eq!(runtime.state(), &PortState::Closed);
        assert_eq!(runtime.desired_identity(), Some("MIDI Mix:MIDI Mix MIDI 1"));
        // First attempt: immediately due, and it says why nothing was opened.
        assert_eq!(
            runtime.attempt(&[], start),
            PortAttempt::Missed(PortMiss::Absent { nearest: None })
        );
        // Not due again before the interval…
        assert_eq!(
            runtime.attempt(&[], start + Duration::from_millis(1999)),
            PortAttempt::Nothing
        );
        // …and due exactly at the interval (2 s, the documented retry).
        assert_eq!(
            runtime.attempt(&ports, start + RETRY_INTERVAL),
            PortAttempt::Open(name.clone())
        );
        runtime.on_failed("no such port");
        assert_eq!(
            runtime.last_error(),
            Some("no such port"),
            "the reason is what the status notice shows"
        );
        // A failed open is retried too (the device may still be settling).
        assert_eq!(
            runtime.attempt(&ports, start + RETRY_INTERVAL * 2),
            PortAttempt::Open(name.clone())
        );
        // Reconnecting: the port answers again.
        runtime.on_opened(&name);
        assert!(runtime.is_open());
        assert_eq!(runtime.state(), &PortState::Open);
        // An open port is not re-opened every frame.
        assert_eq!(
            runtime.attempt(&ports, start + RETRY_INTERVAL * 10),
            PortAttempt::Nothing
        );
        // Unplugged: back in the retry loop, same controller.
        runtime.on_lost("port closed");
        assert!(!runtime.is_open());
        assert_eq!(runtime.desired(), Some(name.as_str()));
        assert_eq!(
            runtime.attempt(&ports, start + RETRY_INTERVAL * 11),
            PortAttempt::Open(name.clone())
        );
    }

    /// The end-to-end of the bug report: a controller unplugged while the app runs,
    /// plugged back in under another ALSA client id.
    #[test]
    fn an_identity_survives_a_replug_in_the_runtime() {
        let start = Instant::now();
        let mut runtime = MidiRuntime::new(Some("MIDI Mix:MIDI Mix MIDI 1 24:0".to_string()));
        // Unplugged (an empty list is what the probe sees at boot when
        // `/dev/snd/seq` is not ready yet, or after the box was pulled out).
        assert!(matches!(
            runtime.attempt(&[], start),
            PortAttempt::Missed(PortMiss::Absent { .. })
        ));
        assert!(!runtime.is_open());
        let line = runtime.status_line().expect("the status says what is missing");
        assert!(line.contains("MIDI Mix:MIDI Mix MIDI 1"), "{line}");
        assert!(!line.contains("unavailable"), "nothing failed: {line}");
        // The retry floor still applies (no lookup every frame).
        assert_eq!(
            runtime.attempt(&[], start + Duration::from_millis(500)),
            PortAttempt::Nothing
        );
        // Plugged back in, with a **new** client id: this is what used to be
        // impossible (the runtime retried the dead `24:0` for ever).
        let ports = vec!["MIDI Mix:MIDI Mix MIDI 1 28:0".to_string()];
        assert_eq!(
            runtime.attempt(&ports, start + RETRY_INTERVAL),
            PortAttempt::Open(ports[0].clone())
        );
        runtime.on_opened(&ports[0]);
        assert!(runtime.is_open());
        assert_eq!(runtime.resolved(), Some(ports[0].as_str()));
        let expected = format!("MIDI: {}", ports[0]);
        assert_eq!(runtime.status_line().as_deref(), Some(expected.as_str()));
        // The stored preference did not change, and re-selecting the same
        // controller (the picker hands back today's full name) is not a change.
        assert_eq!(runtime.desired_identity(), Some("MIDI Mix:MIDI Mix MIDI 1"));
        assert!(!runtime.set_desired(Some(ports[0].clone())));
        assert!(runtime.is_open());
    }

    #[test]
    fn switching_the_port_restarts_the_retry_clock() {
        let start = Instant::now();
        let ports = vec!["a".to_string(), "b".to_string()];
        let mut runtime = MidiRuntime::new(Some("a".to_string()));
        assert_eq!(runtime.attempt(&ports, start), PortAttempt::Open("a".into()));
        runtime.on_opened("a");
        // Same port: no change, the connection is kept.
        assert!(!runtime.set_desired(Some("a".to_string())));
        assert!(runtime.is_open());
        // Another port: closed at once, and the new one is due immediately.
        assert!(runtime.set_desired(Some("b".to_string())));
        assert!(!runtime.is_open());
        assert_eq!(runtime.attempt(&ports, start), PortAttempt::Open("b".into()));
        // `None` = MIDI off: nothing is ever attempted again.
        assert!(runtime.set_desired(None));
        assert_eq!(
            runtime.attempt(&ports, start + RETRY_INTERVAL * 5),
            PortAttempt::Nothing
        );
        // A stray "opened" for a port we no longer want is not a success.
        assert!(runtime.set_desired(Some("c".to_string())));
        runtime.on_opened("b");
        assert!(!runtime.is_open());
        // `c` is not in the list: the attempt is a *lookup* that finds nothing, not
        // an `open` of a dead name.
        assert!(matches!(
            runtime.attempt(&ports, start + RETRY_INTERVAL * 5),
            PortAttempt::Missed(_)
        ));
    }

    #[test]
    fn the_status_line_explains_a_missing_controller() {
        let start = Instant::now();
        let mut runtime = MidiRuntime::new(Some("MIDI Mix".to_string()));
        assert_eq!(runtime.status_line(), None, "nothing to say yet");
        let _ = runtime.attempt(&[], start);
        runtime.on_opened("MIDI Mix");
        assert_eq!(runtime.status_line().as_deref(), Some("MIDI: MIDI Mix"));
        runtime.on_lost("port closed");
        let line = runtime.status_line().expect("a lost port is explained");
        assert!(line.contains("MIDI Mix"), "{line}");
        assert!(line.contains("retrying"), "{line}");
        // No controller selected: the status notice says nothing.
        runtime.set_desired(None);
        assert_eq!(runtime.status_line(), None);
        // A port list failure with no controller selected still speaks.
        let mut broken = MidiRuntime::new(None);
        broken.on_failed("no ALSA sequencer: /dev/snd/seq is missing");
        assert_eq!(
            broken.status_line().as_deref(),
            Some("MIDI: no ALSA sequencer: /dev/snd/seq is missing")
        );
    }

    /// The old line promised "retrying every 2 s" even when the port it retried
    /// could not exist any more.  Each case now says what is actually going to
    /// happen.
    #[test]
    fn the_status_line_does_not_promise_a_retry_that_cannot_succeed() {
        let start = Instant::now();
        // Two ports answer to that identity: only the user can decide.
        let ports = vec![
            "Keystation:Keystation 49 MIDI 1 20:0".to_string(),
            "Keystation:Keystation 49 MIDI 1 24:0".to_string(),
        ];
        let mut ambiguous = MidiRuntime::new(Some("Keystation:Keystation 49 MIDI 1".to_string()));
        assert!(matches!(
            ambiguous.attempt(&ports, start),
            PortAttempt::Missed(PortMiss::Ambiguous(_))
        ));
        let line = ambiguous.status_line().expect("the ambiguity is reported");
        assert!(line.contains("pick one"), "{line}");
        assert!(!line.contains("retrying"), "{line}");
        // Absent: the lookup is repeated, so plugging the controller back in *does*
        // bring it back — say that, not "unavailable".
        let mut absent = MidiRuntime::new(Some("MIDI Mix:MIDI Mix MIDI 1".to_string()));
        assert!(matches!(
            absent.attempt(&[], start),
            PortAttempt::Missed(PortMiss::Absent { .. })
        ));
        let line = absent.status_line().expect("the absence is reported");
        assert!(line.contains("plug the controller in"), "{line}");
        assert!(line.contains("every 2 s"), "{line}");
        assert!(!line.contains("unavailable"), "{line}");
        // Nothing is attempted before the first attempt: no line at all.
        let fresh = MidiRuntime::new(Some("MIDI Mix".to_string()));
        assert_eq!(fresh.status_line(), None);
    }
}
