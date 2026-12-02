//! The discrete scroll EIS takes for the trait's notches.

#![cfg(target_os = "linux")]

use alluno_input_linux::eis::{NOTCH, capability_list, scroll_value};

#[test]
fn a_notch_up_scrolls_up_and_a_notch_right_scrolls_right() {
    assert_eq!(
        scroll_value(1, true),
        -NOTCH,
        "up is a negative vertical value"
    );
    assert_eq!(scroll_value(-2, true), 2 * NOTCH, "down is positive");
    assert_eq!(scroll_value(1, false), NOTCH, "right is positive");
    assert_eq!(scroll_value(i32::MAX, false), i32::MAX, "a flood saturates");
}

#[test]
fn capabilities_are_bound_one_per_argument_and_the_list_ends_at_zero() {
    assert_eq!(
        capability_list(1 | 2 | 16 | 32),
        [1, 2, 16, 32, 0, 0, 0],
        "a pointer asks for each capability on its own, never the mask"
    );
    assert_eq!(capability_list(4), [4, 0, 0, 0, 0, 0, 0]);
    assert_eq!(capability_list(0), [0; 7]);
}
