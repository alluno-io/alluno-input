//! The Wayland layout arithmetic: the box around the outputs, and where an axis value lands in it.

#![cfg(target_os = "linux")]

use alluno_input_linux::wayland::{Rect, axis_point, union};

fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// What the host sends for pixel `pixel` of a span `len` long: the value rounded up so a floor
/// lands back on it.
fn host_value(pixel: i32, len: i32) -> u16 {
    let span = i64::from(len - 1);
    ((i64::from(pixel) * 65535 + span - 1) / span) as u16
}

#[test]
fn the_box_covers_outputs_side_by_side_and_above() {
    let outputs = [
        rect(0, 0, 1920, 1080),
        rect(1920, 0, 1728, 1080),
        rect(-1280, -720, 1280, 720),
    ];
    assert_eq!(union(outputs), Some(rect(-1280, -720, 4928, 1800)));
}

#[test]
fn an_empty_output_adds_nothing_and_no_outputs_give_no_box() {
    assert_eq!(
        union([rect(0, 0, 1920, 1080), rect(5000, 5000, 0, 0)]),
        Some(rect(0, 0, 1920, 1080))
    );
    assert_eq!(union([]), None);
}

#[test]
fn every_pixel_the_host_aims_at_is_the_one_hit() {
    for (start, len) in [(0, 1920), (-1280, 4928), (1920, 1728), (0, 2)] {
        for pixel in 0..len {
            let value = host_value(pixel, len);
            assert_eq!(
                axis_point(value, start, len),
                f64::from(start + pixel),
                "pixel {pixel} of {len} from {start}"
            );
        }
    }
}

#[test]
fn the_ends_of_the_axis_are_the_first_and_last_pixel() {
    assert_eq!(axis_point(0, 1920, 1728), 1920.0);
    assert_eq!(axis_point(65535, 1920, 1728), 1920.0 + 1727.0);
    assert_eq!(axis_point(65535, 0, 1), 0.0, "a one-pixel span stays put");
}
