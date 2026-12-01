//! The wheel values the compositor protocols take for the trait's notches.

#![cfg(target_os = "linux")]

use alluno_input_linux::kwin::{WHEEL_STEP, wheel_value};

#[test]
fn a_notch_up_scrolls_up_and_a_notch_right_scrolls_right() {
    assert_eq!(
        wheel_value(1, true),
        -WHEEL_STEP,
        "up is a negative vertical value"
    );
    assert_eq!(wheel_value(-2, true), 2.0 * WHEEL_STEP, "down is positive");
    assert_eq!(wheel_value(1, false), WHEEL_STEP, "right is positive");
    assert_eq!(wheel_value(0, true), 0.0);
}
