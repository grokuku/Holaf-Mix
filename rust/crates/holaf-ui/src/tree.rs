//! `--tree` and `--script`: the two inspection capabilities of
//! `holaf-ui-snapshot` that no pixel can show.
//!
//! # Why this module exists
//!
//! `holaf-ui-snapshot` renders the *production* UI tree headless and writes a
//! PNG (`crate::raster`).  A picture proves the layout is right but says nothing
//! about *where* a widget is, *what* a widget is called, or whether a click at
//! `(120, 400)` really moves the fader it is supposed to move.  This module adds
//! the two missing views:
//!
//! * [`collect`] — serialise every widget egui laid out in a frame (id, kind,
//!   rectangle, label, state) as JSON: the `--tree FILE.json` flag;
//! * [`Script`] — replay synthetic input (click, drag, wheel, key) frame by
//!   frame before the capture: the `--script FILE.json` flag.
//!
//! # How the rectangles are collected
//!
//! egui 0.37 exposes **no public accessor for the widget rectangle list** of a
//! pass (`Context::_widget_rects` does not exist; `WidgetRects` is `pub(crate)`
//! inside egui, and `Context::interactive_rects_last_pass` returns plain `Rect`s
//! with no id, no label and no state).  Two public doors remain, and this module
//! uses **both**, in this order:
//!
//! 1. **AccessKit** — `Context::enable_accesskit()` makes egui build a full
//!    `accesskit::TreeUpdate` every pass, which is returned in
//!    [`egui::PlatformOutput::accesskit_update`].  Every widget that has an
//!    accessibility node — i.e. every focusable widget plus everything that
//!    called `Response::widget_info` — appears there with its `Role`, its
//!    `bounds` (the rectangle, in points) and its `label`.
//! 2. **The widget itself** — the crate's own widgets (`widgets::buttons`,
//!    `widgets::fader`) call `Response::widget_info(...)` with a real role and
//!    label, so the tree names them (`MONO`, `MUTE`, `EQ`, `Fader Mic`, …)
//!    instead of showing them as anonymous rectangles.
//!
//! Widgets egui draws without any accessibility node (`egui::Painter::text`
//! calls, plain `allocate_exact_size` rows) simply do not appear: a
//! `--tree` is the **interactive** tree, not a dump of every glyph.  That is
//! deliberate — it is the tree a click can land on.
//!
//! # Limits (documented, not hidden)
//!
//! * Rects are in **points** of the logical window (`--width`/`--height`), not
//!   pixels: the same coordinates a `--script` click takes.
//! * A widget egui clips (inside a scroll area) keeps its full rect; the
//!   `interact_rect` (the clipped one) is not reported by AccessKit.  For a
//!   click that distinction is the `--script` player's job (it asks egui).
//! * Text painted by the views (`text_centered`, captions, the device combo
//!   label) is not a widget and has no node.  The *containers* that carry one
//!   are reported with their label where the crate supplies it.
//! * Only the **last** pass of a frame is reported (after egui's multi-pass
//!   layout has settled), which is the layout a capture paints.

use std::collections::HashMap;

use egui::accesskit::{Node, NodeId, Role, TreeUpdate};

/// What kind of element a tree node is, derived from the AccessKit role.
///
/// The JSON names are stable and documented (see `docs/ui-rust-snapshot.md`);
/// unknown roles map to [`ElementKind::Other`] and keep the raw role name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElementKind {
    /// A clickable control (AccessKit `Button`).
    Button,
    /// Text (AccessKit `Label` / `TextRun`).
    Text,
    /// A range control — the faders (`Slider`).
    Slider,
    /// A check box (`CheckBox`).
    CheckBox,
    /// A combo box / pop-up trigger (`ComboBox`, `PopUpButton`).
    Combo,
    /// A window or dialog (`Window`, `Dialog`).
    Window,
    /// A grouping container (no visible surface of its own).
    Group,
    /// Anything else; the AccessKit role name is preserved in `role`.
    Other,
}

impl ElementKind {
    fn from_role(role: Role) -> Self {
        match role {
            Role::Button => Self::Button,
            Role::Label | Role::TextRun => Self::Text,
            Role::Slider => Self::Slider,
            Role::CheckBox => Self::CheckBox,
            Role::ComboBox | Role::EditableComboBox => Self::Combo,
            Role::Window | Role::Dialog => Self::Window,
            // `GenericContainer` is what egui gives a plain `Ui`; `Unknown` is a
            // widget egui registered without any `widget_info` (an `interact`
            // rect alone).  Both are "a region", not a control.
            Role::GenericContainer => Self::Group,
            _ => Self::Other,
        }
    }

    /// The `kind` string written to the JSON.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Button => "button",
            Self::Text => "text",
            Self::Slider => "slider",
            Self::CheckBox => "checkbox",
            Self::Combo => "combo",
            Self::Window => "window",
            Self::Group => "group",
            Self::Other => "other",
        }
    }
}

/// One element of the tree: the JSON object `--tree` writes.
///
/// Field order is the declaration order (`serde_json` keeps it — the workspace
/// enables `preserve_order`), so the file reads top-down like the layout.
#[derive(Debug, Clone, PartialEq)]
pub struct Element {
    /// The egui `Id` of the widget, as a decimal hash (`Id::value()`).
    pub id: u64,
    /// The `kind` string (see [`ElementKind::as_str`]).
    pub kind: String,
    /// The raw AccessKit role name ("Button", "Slider", "GenericContainer", …).
    pub role: String,
    /// `[min_x, min_y, max_x, max_y]` in logical points, when the node has a
    /// rectangle at all (containers do not).
    pub rect: Option<[f32; 4]>,
    /// The accessible label (`MONO`, `Fader Mic`, …) when the widget supplies
    /// one.
    pub label: Option<String>,
    /// The current value of a range widget (the fader's 0.0–1.0 volume).
    pub value: Option<f64>,
    /// Whether the widget is enabled (`disabled` is the negation; both are
    /// written so a reader never has to guess the polarity).
    pub enabled: bool,
    /// Whether egui considers the widget visible this pass.
    pub visible: bool,
    /// Whether the widget senses pointer input (click and/or drag).
    pub clickable: bool,
    /// Whether the widget can hold keyboard focus in this pass.
    pub focusable: bool,
    /// Whether the widget has keyboard focus right now.
    pub focused: bool,
    /// The parent element's id, when AccessKit knows it.
    pub parent: Option<u64>,
    /// Child element ids, in painting order.
    pub children: Vec<u64>,
}

impl Element {
    /// Serialise one element as a JSON object (stable key order).
    pub fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("id".into(), self.id.into());
        map.insert("kind".into(), self.kind.clone().into());
        map.insert("role".into(), self.role.clone().into());
        match self.rect {
            Some([x0, y0, x1, y1]) => {
                map.insert(
                    "rect".into(),
                    serde_json::json!({"min": [round(x0), round(y0)], "max": [round(x1), round(y1)]}),
                );
            }
            None => {
                map.insert("rect".into(), serde_json::Value::Null);
            }
        }
        map.insert(
            "label".into(),
            self.label
                .clone()
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
        );
        map.insert(
            "value".into(),
            self.value
                .map(|v| serde_json::json!(round_f64(v)))
                .unwrap_or(serde_json::Value::Null),
        );
        map.insert("enabled".into(), self.enabled.into());
        map.insert("visible".into(), self.visible.into());
        map.insert("clickable".into(), self.clickable.into());
        map.insert("focusable".into(), self.focusable.into());
        map.insert("focused".into(), self.focused.into());
        map.insert(
            "parent".into(),
            self.parent
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null),
        );
        map.insert("children".into(), self.children.to_vec().into());
        serde_json::Value::Object(map)
    }
}

/// Two decimals: a quarter of a pixel is noise in a layout probe, and the raw
/// f32 (`123.4000015258789`) makes the JSON unreadable.
fn round(value: f32) -> f64 {
    round_f64(value as f64)
}

fn round_f64(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// A whole `--tree` document: the frame's elements plus the window rect.
#[derive(Debug, Clone, PartialEq)]
pub struct Tree {
    pub window: [f32; 4],
    pub elements: Vec<Element>,
}

impl Tree {
    /// Serialise to the JSON document `--tree` writes.
    pub fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert(
            "window".into(),
            serde_json::json!({
                "min": [round(self.window[0]), round(self.window[1])],
                "max": [round(self.window[2]), round(self.window[3])],
            }),
        );
        map.insert(
            "elements".into(),
            self.elements
                .iter()
                .map(Element::to_json)
                .collect::<Vec<_>>()
                .into(),
        );
        serde_json::Value::Object(map)
    }
}

/// Extract the element tree from the AccessKit update of one egui pass.
///
/// `window` is the rectangle egui laid the UI out in (`RawInput::screen_rect`),
/// reported verbatim so a consumer can bound-check a `--script` click.
///
/// `ctx` is only read for the focused widget: AccessKit's `Node` has no
/// "is focused" property here, and the focus is egui memory state
/// (`Context::memory(|m| m.focused())`), which is exactly the id the node
/// carries.
///
/// Returns `None` when the context was not in AccessKit mode (the update is
/// `None`) — the caller must call `Context::enable_accesskit()` (which the
/// snapshot binary does) before the passes it wants to inspect.
pub fn collect(
    ctx: &egui::Context,
    update: Option<&TreeUpdate>,
    window: egui::Rect,
) -> Option<Tree> {
    let update = update?;
    // AccessKit hands `nodes` as a flat `Vec<(NodeId, Node)>` — build the lookup
    // the child links need.
    let by_id: HashMap<NodeId, &Node> = update.nodes.iter().map(|(id, node)| (*id, node)).collect();

    // egui's `Id` and AccessKit's `NodeId` are both just numbers here: the id
    // egui hands to AccessKit is `Id::accesskit_id()`, whose inner value is the
    // `Id::value()` hash.  So the JSON `id` is comparable with
    // `ctx.read_response(Id::new(..))`.
    let to_u64 = |id: &NodeId| -> u64 { id.0 };

    // AccessKit has no parent pointer: derive it from the `children` links egui
    // fills in `accesskit_node_builder`.
    let mut parents: HashMap<NodeId, NodeId> = HashMap::new();
    for (id, node) in &update.nodes {
        for child in node.children() {
            parents.insert(*child, *id);
        }
    }

    let focused = ctx.memory(|memory| memory.focused());

    let elements = update
        .nodes
        .iter()
        .filter_map(|(id, node)| {
            let role = node.role();
            // The two structural nodes AccessKit adds itself (the root window
            // and its generic container) have no bounds: they are the frame,
            // not an element of the UI.  Keep a single `window` entry instead.
            if matches!(role, Role::Window) && node.bounds().is_none() && node.label().is_none() {
                return None;
            }
            let bounds = node.bounds();
            let parent = parents
                .get(id)
                .filter(|parent| by_id.contains_key(parent))
                .map(to_u64);
            // `children()` is the AccessKit link, `push_child` fills it; egui
            // sets it in `accesskit_node_builder`.  Filter dangling ids.
            let children: Vec<u64> = node
                .children()
                .iter()
                .filter(|child| by_id.contains_key(child))
                .map(to_u64)
                .collect();
            let element = Element {
                id: to_u64(id),
                kind: ElementKind::from_role(role).as_str().to_string(),
                role: format!("{role:?}"),
                rect: bounds.map(|b| [b.x0 as f32, b.y0 as f32, b.x1 as f32, b.y1 as f32]),
                label: node.label().map(str::to_string),
                // `NumericValue` is what a `Slider` publishes; egui's own
                // `widget_info` for a slider sets it, and the crate's fader
                // sets it too (see `widgets::fader`).
                value: node.numeric_value(),
                enabled: !node.is_disabled(),
                // AccessKit has no "visible" flag; a node exists only when egui
                // chose to build one, which it does only for visible widgets
                // (`is_accesskit_visible`).  So a node here is visible.
                visible: true,
                clickable: node.supports_action(egui::accesskit::Action::Click),
                focusable: node.supports_action(egui::accesskit::Action::Focus),
                // The Focus action is only reported by egui's
                // `fill_accesskit_node_common` for focusable widgets; the
                // focused one is read from the memory (see above).
                focused: focused.map(|id| id.value()) == Some(to_u64(id)),
                parent,
                children,
            };
            Some(element)
        })
        .collect();

    Some(Tree {
        window: [window.min.x, window.min.y, window.max.x, window.max.y],
        elements,
    })
}

// ---------------------------------------------------------------------------
// --script
// ---------------------------------------------------------------------------

/// One synthetic action of a `--script` file.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// A primary click: pointer down then up at `(x, y)`, one frame apart.
    Click { x: f32, y: f32 },
    /// A primary-button drag from `from` to `to`, spread over `steps` frames
    /// (default 4): pointer down at `from`, moves, then up at `to`.
    Drag {
        from: [f32; 2],
        to: [f32; 2],
        steps: usize,
    },
    /// A mouse wheel at `(x, y)`.
    Wheel { x: f32, y: f32, dy: f32, dx: f32 },
    /// A key press (`pressed` then `pressed: false`, one frame apart).
    Key { key: egui::Key },
}

/// A parsed `--script` document.
///
/// ```json
/// [
///   {"action": "click", "x": 120, "y": 400},
///   {"action": "drag", "from": [120, 400], "to": [120, 250]},
///   {"action": "wheel", "x": 400, "y": 300, "dy": -3},
///   {"action": "key", "key": "Space"}
/// ]
/// ```
///
/// Unknown actions, unknown key names and out-of-window coordinates are
/// **errors**: a script that silently did nothing would make a capture look
/// like a passing test.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Script {
    pub actions: Vec<Action>,
}

impl Script {
    /// Parse the JSON text of a `--script` file.
    ///
    /// `window` is the logical window rect: every coordinate is checked against
    /// it, because a click outside the window can never reach egui (`RawInput`'s
    /// `screen_rect` is the world) and would leave a script quietly inert.
    pub fn parse(text: &str, window: egui::Rect) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
        Self::from_json(&value, window)
    }

    /// Parse an already-decoded JSON value (used by the tests, and by
    /// [`Self::parse`]).
    pub fn from_json(value: &serde_json::Value, window: egui::Rect) -> Result<Self, String> {
        let list = value
            .as_array()
            .ok_or_else(|| "a script must be a JSON array of actions".to_string())?;
        let mut actions = Vec::with_capacity(list.len());
        for (index, item) in list.iter().enumerate() {
            let action =
                Action::from_json(item, window).map_err(|e| format!("action #{index}: {e}"))?;
            actions.push(action);
        }
        Ok(Self { actions })
    }

    /// How many frames the script runs for: one egui frame per input step the
    /// action expands into (see [`Action::frames`]).
    pub fn frame_count(&self) -> usize {
        self.actions.iter().map(Action::frames).sum()
    }
}

impl Action {
    /// Number of egui frames this action spans.
    pub fn frames(&self) -> usize {
        match self {
            // Move, then down, then up.
            Action::Click { .. } => 3,
            // Move, down, `steps` moves, up.
            Action::Drag { steps, .. } => steps + 3,
            // Move, then the wheel.
            Action::Wheel { .. } => 2,
            // Pressed, then released.
            Action::Key { .. } => 2,
        }
    }

    fn from_json(item: &serde_json::Value, window: egui::Rect) -> Result<Self, String> {
        let object = item
            .as_object()
            .ok_or_else(|| "each action must be a JSON object".to_string())?;
        let name = object
            .get("action")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "missing \"action\" field".to_string())?;
        let number = |key: &str| -> Result<f32, String> {
            let value = object
                .get(key)
                .ok_or_else(|| format!("\"{name}\" needs \"{key}\""))?;
            let value = value
                .as_f64()
                .ok_or_else(|| format!("\"{key}\" must be a number, got {value}"))?;
            Ok(value as f32)
        };
        let check = |label: &str, x: f32, y: f32| -> Result<(), String> {
            if !x.is_finite() || !y.is_finite() {
                return Err(format!("{label} ({x}, {y}) is not a finite point"));
            }
            // Inclusive on the far edge: clicking the last pixel column of the
            // window is still inside it.
            if x < window.min.x || x > window.max.x || y < window.min.y || y > window.max.y {
                return Err(format!(
                    "{label} ({x}, {y}) is outside the window [{}, {}]x[{}, {}]",
                    window.min.x, window.min.y, window.max.x, window.max.y
                ));
            }
            Ok(())
        };
        match name {
            "click" => {
                let (x, y) = (number("x")?, number("y")?);
                check("click", x, y)?;
                Ok(Self::Click { x, y })
            }
            "drag" => {
                let (from, to) = (point(object, "from")?, point(object, "to")?);
                check("drag start", from[0], from[1])?;
                check("drag end", to[0], to[1])?;
                let steps = match object.get("steps") {
                    Some(value) => value
                        .as_u64()
                        .ok_or_else(|| "\"steps\" must be a positive integer".to_string())?
                        .clamp(1, 64) as usize,
                    None => 4,
                };
                Ok(Self::Drag { from, to, steps })
            }
            "wheel" => {
                let (x, y) = (number("x")?, number("y")?);
                check("wheel", x, y)?;
                Ok(Self::Wheel {
                    x,
                    y,
                    dy: number("dy").unwrap_or(0.0),
                    dx: number("dx").unwrap_or(0.0),
                })
            }
            "key" => {
                let name = object
                    .get("key")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| "\"key\" needs a \"key\" name".to_string())?;
                let key = parse_key(name).ok_or_else(|| {
                    format!(
                        "unknown key {name:?} (try Space, Enter, Escape, Tab, A..Z, 0..9, F1..F16)"
                    )
                })?;
                Ok(Self::Key { key })
            }
            other => Err(format!("unknown action {other:?} (click|drag|wheel|key)")),
        }
    }

    /// Expand this action into the `egui::Event` batches of its frames.
    ///
    /// Each inner vector is what one egui pass sees: egui's interaction layer
    /// reads pointer state from the *previous* frame too (a click is a press at
    /// frame N and a release at N+1), so the action's frames are consecutive —
    /// the caller runs them in order without anything in between.
    ///
    /// Every pointer action opens with a **move-only** frame: egui resolves the
    /// widget under the pointer from the position the *previous* pass stored, so
    /// a press delivered in the same frame as its `PointerMoved` lands on
    /// nothing.  A real backend sends the move and the press in separate frames
    /// (that is what a mouse driver does), and a script has to do the same.
    pub fn events(&self) -> Vec<Vec<egui::Event>> {
        use egui::{Event, Modifiers, PointerButton, Pos2};
        let none = Modifiers::NONE;
        match self {
            Action::Click { x, y } => {
                let pos = Pos2::new(*x, *y);
                vec![
                    // Frame 1: the pointer arrives (hit-testing input).
                    vec![Event::PointerMoved(pos)],
                    // Frame 2: the press, on the widget the previous pass saw.
                    vec![Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: none,
                    }],
                    // Frame 3: the release — a click is press then release.
                    vec![Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: false,
                        modifiers: none,
                    }],
                ]
            }
            Action::Drag { from, to, steps } => {
                let start = Pos2::new(from[0], from[1]);
                let end = Pos2::new(to[0], to[1]);
                let mut frames = Vec::with_capacity(steps + 3);
                // Frame 1: the pointer arrives.
                frames.push(vec![Event::PointerMoved(start)]);
                // Frame 2: the press.
                frames.push(vec![Event::PointerButton {
                    pos: start,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: none,
                }]);
                // Frames 3..: the travel.
                let count = (*steps).max(1);
                for step in 1..=count {
                    let t = step as f32 / count as f32;
                    let pos = Pos2::new(
                        start.x + (end.x - start.x) * t,
                        start.y + (end.y - start.y) * t,
                    );
                    frames.push(vec![Event::PointerMoved(pos)]);
                }
                // Last: the release at the destination.
                frames.push(vec![Event::PointerButton {
                    pos: end,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: none,
                }]);
                frames
            }
            // The wheel needs the pointer position *and* the wheel in the same
            // pass: egui reads the scroll delta for the widget already under the
            // pointer from the previous pass, so the move comes first.
            Action::Wheel { x, y, dy, dx } => vec![
                vec![Event::PointerMoved(Pos2::new(*x, *y))],
                vec![Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::Vec2::new(*dx, *dy),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: none,
                }],
            ],
            Action::Key { key } => vec![
                vec![Event::Key {
                    key: *key,
                    physical_key: Some(*key),
                    pressed: true,
                    repeat: false,
                    modifiers: none,
                }],
                vec![Event::Key {
                    key: *key,
                    physical_key: Some(*key),
                    pressed: false,
                    repeat: false,
                    modifiers: none,
                }],
            ],
        }
    }
}

/// Parse a `(x, y)` pair out of a JSON array `[x, y]`.
fn point(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<[f32; 2], String> {
    let value = object
        .get(key)
        .ok_or_else(|| format!("missing \"{key}\" (expected [x, y])"))?;
    let array = value
        .as_array()
        .filter(|array| array.len() == 2)
        .ok_or_else(|| format!("\"{key}\" must be an [x, y] pair"))?;
    let x = array[0]
        .as_f64()
        .ok_or_else(|| format!("\"{key}\" x must be a number"))?;
    let y = array[1]
        .as_f64()
        .ok_or_else(|| format!("\"{key}\" y must be a number"))?;
    Ok([x as f32, y as f32])
}

/// Map a key name to `egui::Key`.
///
/// The names are egui's own ([`egui::Key::name`], case-insensitive) plus the
/// usual aliases (`Return` → `Enter`, `Esc` → `Escape`, `Space` → `Space`,
/// `" "` → `Space`).  No `FromStr` exists in egui 0.37, hence the table.
pub fn parse_key(name: &str) -> Option<egui::Key> {
    use egui::Key;
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    let key = match lower.as_str() {
        "space" | " " => Key::Space,
        "enter" | "return" => Key::Enter,
        "escape" | "esc" => Key::Escape,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "insert" | "ins" => Key::Insert,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "page_up" => Key::PageUp,
        "pagedown" | "page_down" => Key::PageDown,
        "arrowup" | "up" => Key::ArrowUp,
        "arrowdown" | "down" => Key::ArrowDown,
        "arrowleft" | "left" => Key::ArrowLeft,
        "arrowright" | "right" => Key::ArrowRight,
        "minus" | "-" => Key::Minus,
        "plus" | "+" => Key::Plus,
        "equals" | "=" => Key::Equals,
        "period" | "." => Key::Period,
        "comma" | "," => Key::Comma,
        "slash" | "/" => Key::Slash,
        "colon" | ":" => Key::Colon,
        "semicolon" | ";" => Key::Semicolon,
        "backslash" | "\\" => Key::Backslash,
        "pipe" | "|" => Key::Pipe,
        "backtick" | "`" => Key::Backtick,
        "quote" | "'" => Key::Quote,
        "0" => Key::Num0,
        "1" => Key::Num1,
        "2" => Key::Num2,
        "3" => Key::Num3,
        "4" => Key::Num4,
        "5" => Key::Num5,
        "6" => Key::Num6,
        "7" => Key::Num7,
        "8" => Key::Num8,
        "9" => Key::Num9,
        "a" => Key::A,
        "b" => Key::B,
        "c" => Key::C,
        "d" => Key::D,
        "e" => Key::E,
        "f" => Key::F,
        "g" => Key::G,
        "h" => Key::H,
        "i" => Key::I,
        "j" => Key::J,
        "k" => Key::K,
        "l" => Key::L,
        "m" => Key::M,
        "n" => Key::N,
        "o" => Key::O,
        "p" => Key::P,
        "q" => Key::Q,
        "r" => Key::R,
        "s" => Key::S,
        "t" => Key::T,
        "u" => Key::U,
        "v" => Key::V,
        "w" => Key::W,
        "x" => Key::X,
        "y" => Key::Y,
        "z" => Key::Z,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        "f13" => Key::F13,
        "f14" => Key::F14,
        "f15" => Key::F15,
        "f16" => Key::F16,
        _ => return None,
    };
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window() -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))
    }

    #[test]
    fn parse_key_knows_the_names_a_script_uses() {
        assert_eq!(parse_key("Space"), Some(egui::Key::Space));
        assert_eq!(parse_key("space"), Some(egui::Key::Space));
        assert_eq!(parse_key("RETURN"), Some(egui::Key::Enter));
        assert_eq!(parse_key("a"), Some(egui::Key::A));
        assert_eq!(parse_key("F7"), Some(egui::Key::F7));
        assert_eq!(parse_key("nope"), None);
        assert_eq!(parse_key(""), None);
    }

    #[test]
    fn a_script_parses_the_documented_shape() {
        let script = Script::parse(
            r#"[
                {"action": "click", "x": 120, "y": 400},
                {"action": "drag", "from": [120, 400], "to": [120, 250]},
                {"action": "wheel", "x": 400, "y": 300, "dy": -3},
                {"action": "key", "key": "Space"}
            ]"#,
            window(),
        )
        .expect("the documented example parses");
        assert_eq!(script.actions.len(), 4);
        assert_eq!(
            script.actions[1],
            Action::Drag {
                from: [120.0, 400.0],
                to: [120.0, 250.0],
                steps: 4,
            }
        );
        // 3 (click) + 7 (drag: 4 steps + move/down/up) + 2 (wheel) + 2 (key).
        assert_eq!(script.frame_count(), 14);
    }

    #[test]
    fn an_unknown_action_is_an_error_naming_the_index() {
        let err = Script::parse(
            r#"[{"action": "click", "x": 1, "y": 1}, {"action": "tap"}]"#,
            window(),
        )
        .expect_err("tap is not an action");
        assert!(err.contains("action #1"), "{err}");
        assert!(err.contains("unknown action"), "{err}");
    }

    #[test]
    fn an_unknown_key_is_an_error() {
        let err = Script::parse(r#"[{"action": "key", "key": "Frobnicate"}]"#, window())
            .expect_err("Frobnicate is not a key");
        assert!(err.contains("unknown key"), "{err}");
        assert!(err.contains("Frobnicate"), "{err}");
    }

    #[test]
    fn a_click_outside_the_window_is_an_error() {
        let err = Script::parse(r#"[{"action": "click", "x": 900, "y": 10}]"#, window())
            .expect_err("outside the window");
        assert!(err.contains("outside the window"), "{err}");
        // Negative coordinates too — the window starts at (0, 0).
        let err = Script::parse(
            r#"[{"action": "drag", "from": [-1, 10], "to": [10, 10]}]"#,
            window(),
        )
        .expect_err("negative x");
        assert!(err.contains("drag start"), "{err}");
    }

    #[test]
    fn a_non_array_script_and_a_missing_field_are_errors() {
        assert!(Script::parse("{}", window())
            .unwrap_err()
            .contains("JSON array"));
        assert!(Script::parse(r#"[{"action": "click", "x": 10}]"#, window())
            .unwrap_err()
            .contains("\"y\""));
        assert!(Script::parse(r#"[{"x": 10, "y": 10}]"#, window())
            .unwrap_err()
            .contains("\"action\""));
    }

    #[test]
    fn a_drag_spreads_over_its_steps_and_ends_with_a_release() {
        let action = Action::Drag {
            from: [100.0, 400.0],
            to: [100.0, 200.0],
            steps: 4,
        };
        let frames = action.events();
        assert_eq!(frames.len(), 7);
        // Frame 0 is the move-only pass: egui hit-tests from the previous one.
        assert_eq!(
            frames[0],
            vec![egui::Event::PointerMoved(egui::pos2(100.0, 400.0))]
        );
        assert!(matches!(
            frames[1][0],
            egui::Event::PointerButton { pressed: true, .. }
        ));
        for (index, frame) in frames[2..=5].iter().enumerate() {
            let egui::Event::PointerMoved(pos) = frame[0] else {
                panic!("step must move the pointer");
            };
            assert_eq!(pos.x, 100.0);
            // 1/4, 2/4, 3/4, 4/4 of the 200 px travel.
            assert!((pos.y - (400.0 - 50.0 * (index + 1) as f32)).abs() < 1e-3);
        }
        assert!(matches!(
            frames[6][0],
            egui::Event::PointerButton { pressed: false, pos, .. } if pos.y == 200.0
        ));
    }

    #[test]
    fn a_wheel_action_moves_the_pointer_first() {
        let frames = Action::Wheel {
            x: 10.0,
            y: 20.0,
            dy: -3.0,
            dx: 0.0,
        }
        .events();
        assert_eq!(frames.len(), 2);
        assert_eq!(
            frames[0],
            vec![egui::Event::PointerMoved(egui::pos2(10.0, 20.0))]
        );
        assert!(matches!(frames[1][0], egui::Event::MouseWheel { delta, .. } if delta.y == -3.0));
    }

    #[test]
    fn a_key_action_presses_then_releases() {
        let frames = Action::Key {
            key: egui::Key::Space,
        }
        .events();
        assert_eq!(frames.len(), 2);
        assert!(matches!(
            frames[0][0],
            egui::Event::Key {
                pressed: true,
                key: egui::Key::Space,
                ..
            }
        ));
        assert!(matches!(
            frames[1][0],
            egui::Event::Key {
                pressed: false,
                key: egui::Key::Space,
                ..
            }
        ));
    }

    #[test]
    fn the_tree_serialises_the_documented_schema() {
        let element = Element {
            id: 42,
            kind: "button".into(),
            role: "Button".into(),
            rect: Some([10.0, 20.0, 60.5, 44.0]),
            label: Some("MONO".into()),
            value: None,
            enabled: true,
            visible: true,
            clickable: true,
            focusable: true,
            focused: false,
            parent: Some(7),
            children: vec![],
        };
        let json = element.to_json();
        assert_eq!(json["id"], 42);
        assert_eq!(json["kind"], "button");
        assert_eq!(json["rect"]["min"][0], 10.0);
        assert_eq!(json["rect"]["max"][0], 60.5);
        assert_eq!(json["label"], "MONO");
        assert_eq!(json["clickable"], true);
        assert_eq!(json["value"], serde_json::Value::Null);

        let tree = Tree {
            window: [0.0, 0.0, 800.0, 600.0],
            elements: vec![element],
        };
        let value = tree.to_json();
        assert_eq!(value["window"]["max"][1], 600.0);
        assert_eq!(value["elements"].as_array().unwrap().len(), 1);
        // The document round-trips through serde_json (parsable by any consumer).
        let text = serde_json::to_string_pretty(&value).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["elements"][0]["label"], "MONO");
    }

    #[test]
    fn no_accesskit_update_means_no_tree() {
        let ctx = egui::Context::default();
        let tree = collect(&ctx, None, window());
        assert!(tree.is_none(), "no AccessKit update -> no tree");
    }

    /// The whole mechanism on a real `egui::Context`: a scripted drag on the
    /// demo UI's Mic fader moves its value in the tree.
    ///
    /// This is the in-process twin of `tests/snapshot_tree_script.rs` (which
    /// spawns the binary): it runs the same production `holaf_ui::render`, the
    /// same event frames, and asserts the `--tree` document shows the move —
    /// and that the move is exactly the drag's geometry, not a coincidence.
    #[test]
    fn a_scripted_drag_moves_the_fader_in_the_tree() {
        let window_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut state = crate::AppState::demo();
        let mut time = 1.4;
        let play = |state: &mut crate::AppState, events: Vec<egui::Event>, time: &mut f64| {
            *time += 1.0 / 60.0;
            crate::raster::render_frame_in_canvas_with_events(
                &ctx,
                egui::vec2(800.0, 600.0),
                window_rect,
                *time,
                1,
                egui::Color32::BLACK,
                events,
                |ui| crate::render(state, ui),
            )
        };

        // Settle the layout (the first passes size the window and the strips).
        for _ in 0..3 {
            play(&mut state, Vec::new(), &mut time);
        }
        let before = {
            let frame = play(&mut state, Vec::new(), &mut time);
            collect(&ctx, frame.accesskit.as_ref(), window_rect).expect("accesskit tree")
        };
        let fader_rect = |tree: &Tree, label: &str| -> [f32; 4] {
            tree.elements
                .iter()
                .find(|element| element.kind == "slider" && element.label.as_deref() == Some(label))
                .and_then(|element| element.rect)
                .unwrap_or_else(|| panic!("the {label} fader must be in the tree"))
        };
        let value_of = |tree: &Tree, label: &str| -> f64 {
            tree.elements
                .iter()
                .find(|element| element.kind == "slider" && element.label.as_deref() == Some(label))
                .and_then(|element| element.value)
                .unwrap_or_else(|| panic!("the {label} fader must have a value"))
        };
        let rect = fader_rect(&before, "Mic");
        let before_value = value_of(&before, "Mic");
        assert!(
            before_value > 0.3,
            "the demo Mic fader starts high: {before_value}"
        );

        // Drag from the rail's upper third to near its bottom: the fader maps
        // bottom = 0, top = 1, so the value must drop.
        let x = (rect[0] + rect[2]) / 2.0;
        let from_y = rect[1] + (rect[3] - rect[1]) * 0.3;
        let to_y = rect[3] - (rect[3] - rect[1]) * 0.1;
        let drag = Action::Drag {
            from: [x, from_y],
            to: [x, to_y],
            steps: 5,
        };
        for events in drag.events() {
            play(&mut state, events, &mut time);
        }
        // One settle pass: the release is seen by the next pass.
        let frame = play(&mut state, Vec::new(), &mut time);
        let after = collect(&ctx, frame.accesskit.as_ref(), window_rect).expect("accesskit tree");
        let after_value = value_of(&after, "Mic");

        assert!(
            after_value < before_value - 0.2,
            "the drag down the rail must lower the fader: {before_value} -> {after_value}"
        );
        // The value lands where the drag pointed: `(bottom - y) / height`.
        let expected = ((rect[3] - to_y) / (rect[3] - rect[1])).clamp(0.0, 1.0);
        assert!(
            (after_value - expected as f64).abs() < 0.06,
            "the fader follows the pointer: expected ~{expected}, got {after_value}"
        );
        // The other faders did not move.
        for label in ["Default", "Web", "Chat", "Casque", "HP", "Mix Out"] {
            assert_eq!(
                value_of(&before, label),
                value_of(&after, label),
                "{label} must not move"
            );
        }
    }
}
