//! Guards src/devices.rs: the events that take a virtual pen out of range before it goes away.

#![cfg(target_os = "linux")]

use alluno_input_core::PenState;
use alluno_input_linux::devices::pen_leaving;
use alluno_input_linux::uinput::{BTN_STYLUS, BTN_TOOL_PEN, BTN_TOOL_RUBBER, BTN_TOUCH, EV_KEY};

fn hovering() -> PenState {
    PenState {
        in_range: true,
        ..PenState::default()
    }
}

/// A pen destroyed while its tool was still in range vanished from under the compositor
/// mid-hover, since nothing released the tool first.
#[test]
fn regression_a_pen_leaves_range_before_it_goes_away() {
    assert_eq!(pen_leaving(Some(hovering())), [(EV_KEY, BTN_TOOL_PEN, 0)]);
    let pressed = PenState {
        down: true,
        barrel: true,
        ..hovering()
    };
    assert_eq!(
        pen_leaving(Some(pressed)),
        [
            (EV_KEY, BTN_TOUCH, 0),
            (EV_KEY, BTN_STYLUS, 0),
            (EV_KEY, BTN_TOOL_PEN, 0)
        ]
    );
    let erasing = PenState {
        eraser: true,
        ..hovering()
    };
    assert_eq!(pen_leaving(Some(erasing)), [(EV_KEY, BTN_TOOL_RUBBER, 0)]);
}

#[test]
fn a_pen_never_reported_or_already_out_of_range_sends_nothing() {
    assert!(pen_leaving(None).is_empty());
    assert!(pen_leaving(Some(PenState::default())).is_empty());
}
