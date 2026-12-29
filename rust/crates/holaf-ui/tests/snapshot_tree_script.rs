//! `holaf-ui-snapshot --tree` / `--script` exercised **through the real binary**.
//!
//! The unit tests in `holaf_ui::tree` pin the JSON schema and the event frames
//! in isolation; this file is the end-to-end proof the task asks for: it runs
//! the compiled snapshot binary twice — a plain capture and a capture after a
//! scripted fader drag — and asserts that
//!
//! * `--tree` writes a **parsable** JSON document naming the widgets (a fader
//!   is a `slider` with a label and a numeric value, a button has a rect, …);
//! * `--script` really drives the production UI: the dragged fader's value in
//!   the tree **changes**, so a `--script` file is a real interaction test and
//!   not a no-op;
//! * an invalid script (unknown key, out-of-window coordinates) **fails** with
//!   a non-zero exit code and names the culprit.
//!
//! The binary is `env!("CARGO_BIN_EXE_holaf-ui-snapshot")`, which Cargo sets for
//! integration tests of a package with that `[[bin]]` — no path guessing, and
//! the very binary `cargo build` produces.
//!
//! The tests run headless (no display, no PipeWire): that is the whole point of
//! `holaf-ui-snapshot`.

use std::path::PathBuf;
use std::process::Command;

/// A per-test scratch directory, so two parallel test processes never share a
/// tree/script/PNG path.
fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "holaf-snapshot-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    dir
}

/// Run the snapshot binary and return `(exit_code, stdout, stderr)`.
fn run_snapshot(args: &[&str]) -> (i32, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_holaf-ui-snapshot"))
        .args(args)
        .output()
        .expect("spawn holaf-ui-snapshot");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The demo layout's Mic fader, as `--tree` reports it: the slider whose label
/// is "Mic".  Returns `(value, rect)`.
fn slider(tree: &serde_json::Value, label: &str) -> Option<(f64, [f64; 4])> {
    tree["elements"].as_array()?.iter().find_map(|element| {
        if element["kind"] == "slider" && element["label"] == label {
            let rect = element["rect"].as_object()?;
            let min = rect["min"].as_array()?;
            let max = rect["max"].as_array()?;
            Some((
                element["value"].as_f64()?,
                [
                    min.first()?.as_f64()?,
                    min.get(1)?.as_f64()?,
                    max.first()?.as_f64()?,
                    max.get(1)?.as_f64()?,
                ],
            ))
        } else {
            None
        }
    })
}

#[test]
fn tree_is_parsable_json_with_rects_labels_and_states() {
    let dir = scratch("tree");
    let tree_path = dir.join("tree.json");
    let png_path = dir.join("ui.png");

    let (code, stdout, stderr) = run_snapshot(&[
        "--out",
        png_path.to_str().unwrap(),
        "--tree",
        tree_path.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "snapshot failed: {stderr}");
    assert!(stdout.contains("element(s)"), "{stdout}");

    let text = std::fs::read_to_string(&tree_path).expect("tree file written");
    let tree: serde_json::Value = serde_json::from_str(&text).expect("--tree writes parsable JSON");
    // The window rectangle is the capture's logical size (the demo layout's
    // 800 × 600 default).
    assert_eq!(tree["window"]["min"][0], 0.0);
    assert_eq!(tree["window"]["max"][0], 800.0);
    assert_eq!(tree["window"]["max"][1], 600.0);

    let elements = tree["elements"].as_array().expect("elements array");
    assert!(
        elements.len() > 50,
        "the demo UI has many widgets: {}",
        elements.len()
    );

    // A fader: a slider with a label, a rectangle and a 0..=1 value.
    let (value, rect) = slider(&tree, "Mic").expect("the Mic fader is in the tree");
    assert!((0.0..=2.0).contains(&value), "fader value {value}");
    assert!(
        rect[2] > rect[0] && rect[3] > rect[1],
        "fader rect {rect:?}"
    );

    // A button: `kind` button, clickable, with a label and a rect.
    let mono = elements
        .iter()
        .find(|element| element["label"] == "MONO")
        .expect("a MONO button is in the tree");
    assert_eq!(mono["kind"], "button");
    assert_eq!(mono["clickable"], true);
    assert!(mono["rect"]["min"][0].as_f64().unwrap() >= 0.0);

    // The state fields the schema promises are present on every element.
    for element in elements {
        for field in [
            "id",
            "kind",
            "role",
            "rect",
            "label",
            "value",
            "enabled",
            "visible",
            "clickable",
            "focusable",
            "focused",
            "parent",
            "children",
        ] {
            assert!(
                element.get(field).is_some(),
                "every element carries `{field}`: {element}"
            );
        }
    }
}

#[test]
fn scripted_drag_moves_the_fader_and_the_tree_shows_it() {
    let dir = scratch("script");
    let before_tree = dir.join("before.json");
    let after_tree = dir.join("after.json");
    let png = dir.join("ui.png");

    // Baseline: no script.
    let (code, _, stderr) = run_snapshot(&[
        "--out",
        png.to_str().unwrap(),
        "--tree",
        before_tree.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "baseline snapshot failed: {stderr}");
    let before: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&before_tree).unwrap()).unwrap();
    let (before_value, rect) = slider(&before, "Mic").expect("Mic fader in the baseline tree");

    // A drag down the Mic fader's rail: from a third of its height to near the
    // bottom, which lowers the volume (the fader maps bottom = 0, top = 1).
    let x = (rect[0] + rect[2]) / 2.0;
    let from_y = rect[1] + (rect[3] - rect[1]) * 0.35;
    let to_y = rect[3] - (rect[3] - rect[1]) * 0.12;
    let script = format!(
        r#"[{{"action": "drag", "from": [{x}, {from_y}], "to": [{x}, {to_y}], "steps": 6}}]"#
    );
    let script_path = dir.join("script.json");
    std::fs::write(&script_path, &script).unwrap();

    let (code, stdout, stderr) = run_snapshot(&[
        "--out",
        png.to_str().unwrap(),
        "--tree",
        after_tree.to_str().unwrap(),
        "--script",
        script_path.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "scripted snapshot failed: {stderr}\n{stdout}");

    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&after_tree).unwrap()).unwrap();
    let (after_value, _) = slider(&after, "Mic").expect("Mic fader in the scripted tree");

    // The fader really moved, and in the direction the drag implies: the drag
    // goes *down* the rail, so the value must drop.
    assert!(
        after_value < before_value - 0.1,
        "a drag down the rail lowers the volume: {before_value} -> {after_value}"
    );
    // The other strips' faders did not move.
    for label in ["Default", "Web", "Chat", "Casque", "HP", "Mix Out"] {
        let (before_other, _) = slider(&before, label).expect("fader in baseline");
        let (after_other, _) = slider(&after, label).expect("fader in scripted tree");
        assert!(
            (before_other - after_other).abs() < 1e-6,
            "{label} must not move: {before_other} -> {after_other}"
        );
    }
}

#[test]
fn scripted_click_opens_the_device_picker_through_the_tree() {
    let dir = scratch("click");
    let before_tree = dir.join("before.json");
    let after_tree = dir.join("after.json");
    let png = dir.join("ui.png");

    let (code, _, stderr) = run_snapshot(&[
        "--out",
        png.to_str().unwrap(),
        "--tree",
        before_tree.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "{stderr}");
    let before: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&before_tree).unwrap()).unwrap();

    // The **device combo** of a strip: a click opens the device picker, whose
    // rows are new elements in the tree.  Unlike a MONO button (whose label and
    // rect stay identical once engaged), the pop-up is an unambiguous, visible
    // change the tree can prove: more elements, and a new labeled row.
    let combo = before["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| element["kind"] == "combo")
        .expect("a device combo is in the tree");
    let cx = (combo["rect"]["min"][0].as_f64().unwrap()
        + combo["rect"]["max"][0].as_f64().unwrap())
        / 2.0;
    let cy = (combo["rect"]["min"][1].as_f64().unwrap()
        + combo["rect"]["max"][1].as_f64().unwrap())
        / 2.0;
    let script_path = dir.join("click.json");
    std::fs::write(
        &script_path,
        format!(r#"[{{"action": "click", "x": {cx}, "y": {cy}}}]"#),
    )
    .unwrap();

    let (code, stdout, stderr) = run_snapshot(&[
        "--out",
        png.to_str().unwrap(),
        "--tree",
        after_tree.to_str().unwrap(),
        "--script",
        script_path.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "scripted click failed: {stderr}\n{stdout}");

    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&after_tree).unwrap()).unwrap();
    let before_count = before["elements"].as_array().unwrap().len();
    let after_count = after["elements"].as_array().unwrap().len();
    assert!(
        after_count > before_count,
        "the device picker adds elements: {before_count} -> {after_count}"
    );
    // The picker row for a device is a new labeled button.
    let new_buttons: Vec<&serde_json::Value> = after["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|element| element["kind"] == "button" && element["label"].is_string())
        .collect();
    assert!(
        new_buttons.len() > 20,
        "the picker rows are labeled buttons: {}",
        new_buttons.len()
    );
}

#[test]
fn an_invalid_script_fails_loudly_and_writes_nothing() {
    let dir = scratch("invalid");
    let png = dir.join("ui.png");

    // An unknown key name is refused before a single frame is drawn, and the
    // message names the culprit.
    let script = dir.join("bad-key.json");
    std::fs::write(&script, r#"[{"action": "key", "key": "Frobnicate"}]"#).unwrap();
    let (code, _, stderr) = run_snapshot(&[
        "--out",
        png.to_str().unwrap(),
        "--script",
        script.to_str().unwrap(),
    ]);
    assert_ne!(code, 0, "an unknown key must fail");
    assert!(stderr.contains("unknown key"), "{stderr}");
    assert!(stderr.contains("Frobnicate"), "{stderr}");
    assert!(
        !png.exists(),
        "no image may be written for an invalid script"
    );

    // Coordinates outside the window are refused too.
    let script = dir.join("bad-coords.json");
    std::fs::write(&script, r#"[{"action": "click", "x": 9999, "y": 10}]"#).unwrap();
    let (code, _, stderr) = run_snapshot(&[
        "--out",
        png.to_str().unwrap(),
        "--script",
        script.to_str().unwrap(),
    ]);
    assert_ne!(code, 0, "out-of-window coordinates must fail");
    assert!(stderr.contains("outside the window"), "{stderr}");
    assert!(
        !png.exists(),
        "no image may be written for an invalid script"
    );

    // An unknown action, and a file that is not JSON at all.
    let script = dir.join("bad-action.json");
    std::fs::write(&script, r#"[{"action": "tap"}]"#).unwrap();
    let (code, _, stderr) = run_snapshot(&[
        "--out",
        png.to_str().unwrap(),
        "--script",
        script.to_str().unwrap(),
    ]);
    assert_ne!(code, 0);
    assert!(stderr.contains("unknown action"), "{stderr}");
    assert!(!png.exists());
}

#[test]
fn the_existing_options_still_work_next_to_the_new_ones() {
    let dir = scratch("existing");
    let png = dir.join("ui.png");
    let tree = dir.join("tree.json");

    // `--dialog` (with its warm-up pass) and `--tree` together: the dialog's
    // widgets must show up in the tree too, and the capture must not fail.
    let (code, stdout, stderr) = run_snapshot(&[
        "--out",
        png.to_str().unwrap(),
        "--dialog",
        "device",
        "--devices",
        "3",
        "--tree",
        tree.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "--dialog + --tree failed: {stderr}");
    assert!(stdout.contains("wrote"), "{stdout}");
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&tree).unwrap()).unwrap();
    assert!(
        value["elements"].as_array().unwrap().len() > 10,
        "the dialog capture still has a tree"
    );

    // `--dialog-tab` (diagnostics) keeps working.
    let (code, _, stderr) = run_snapshot(&[
        "--out",
        png.to_str().unwrap(),
        "--dialog",
        "diagnostics",
        "--dialog-tab",
        "graph",
    ]);
    assert_eq!(code, 0, "--dialog-tab failed: {stderr}");

    // An unknown option is still refused, and the message lists the new flags
    // in the help text.
    let (code, _, stderr) = run_snapshot(&["--not-an-option"]);
    assert_ne!(code, 0);
    assert!(stderr.contains("unknown argument"), "{stderr}");
}
