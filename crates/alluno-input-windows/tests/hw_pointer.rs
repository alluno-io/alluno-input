//! Guards src/pointer.rs on an interactive desktop: the Synthetic Pointer pen and touch screen land
//! where their 0..=65535 coordinates fall on the virtual desktop, hover, touch down and lift.
//! Run: cargo test -p alluno-input-windows --test hw_pointer -- --ignored --test-threads=1

#![cfg(target_os = "windows")]

mod common;

use std::time::Duration;

use alluno_input_core::{Host, Options, PenState, TouchContact, TouchState};
use alluno_input_windows::Input;
use common::{
    Recorder, Seen, axis_of, centre, monitor_rect, physical_pixels, primary_monitor,
    virtual_desktop,
};
use windows::Win32::UI::WindowsAndMessaging::{
    PT_PEN, PT_TOUCH, WM_POINTERDOWN, WM_POINTERUP, WM_POINTERUPDATE,
};

const REPORT: Duration = Duration::from_secs(3);

fn near(recorder: &Recorder, seen: &Seen) -> bool {
    let middle = centre(recorder.rect);
    let desktop = virtual_desktop();
    let slack = ((desktop.right - desktop.left) / 100).max(4);
    (seen.x - middle.x).abs() <= slack && (seen.y - middle.y).abs() <= slack
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn the_user_pen_hovers_touches_down_and_lifts_on_the_virtual_desktop() {
    physical_pixels();
    let input = Input::open(Options::default()).expect("input");
    let mut pen = input.user_pen().expect("the Synthetic Pointer pen");
    let recorder = Recorder::at(centre(monitor_rect(primary_monitor())), 300);
    let (x, y) = axis_of(centre(recorder.rect), virtual_desktop());
    let hover = PenState {
        x,
        y,
        in_range: true,
        ..PenState::default()
    };
    pen.report(&hover).expect("hover");
    let seen = recorder
        .wait_for(REPORT, |seen| {
            seen.message == WM_POINTERUPDATE && seen.pointer == Some(PT_PEN)
        })
        .expect("the hover reached the window under it");
    assert!(
        near(&recorder, &seen),
        "the pen hovered at {seen:?}, off the window's centre"
    );
    pen.report(&PenState {
        down: true,
        pressure: 2_000,
        ..hover
    })
    .expect("down");
    assert!(
        recorder
            .wait_for(REPORT, |seen| seen.message == WM_POINTERDOWN
                && seen.pointer == Some(PT_PEN))
            .is_some()
    );
    pen.report(&hover).expect("up");
    assert!(
        recorder
            .wait_for(REPORT, |seen| seen.message == WM_POINTERUP
                && seen.pointer == Some(PT_PEN))
            .is_some()
    );
    pen.report(&PenState::default()).expect("out of range");
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn the_user_touch_screen_lands_a_finger_and_lifts_it_on_the_virtual_desktop() {
    physical_pixels();
    let input = Input::open(Options::default()).expect("input");
    let mut touch = input
        .user_touch()
        .expect("the Synthetic Pointer touch screen");
    let recorder = Recorder::at(centre(monitor_rect(primary_monitor())), 300);
    let (x, y) = axis_of(centre(recorder.rect), virtual_desktop());
    let finger = TouchContact {
        id: 1,
        x,
        y,
        pressure: 1_000,
        down: true,
        ..TouchContact::default()
    };
    touch
        .report(&TouchState {
            contacts: vec![finger],
        })
        .expect("down");
    let mut seen = recorder.pump(Duration::from_millis(100));
    touch
        .report(&TouchState {
            contacts: vec![TouchContact {
                down: false,
                ..finger
            }],
        })
        .expect("up");
    seen.extend(recorder.pump(REPORT));
    let landed = seen
        .iter()
        .find(|seen| seen.message == WM_POINTERDOWN && seen.pointer == Some(PT_TOUCH))
        .expect("the finger landed on the window under it");
    assert!(
        near(&recorder, landed),
        "the finger landed at {landed:?}, off the window's centre"
    );
    assert!(
        seen.iter()
            .any(|seen| seen.message == WM_POINTERUP && seen.pointer == Some(PT_TOUCH)),
        "the finger never lifted: {seen:?}"
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn two_fingers_land_together_and_lift_together() {
    physical_pixels();
    let input = Input::open(Options::default()).expect("input");
    let mut touch = input
        .user_touch()
        .expect("the Synthetic Pointer touch screen");
    let recorder = Recorder::at(centre(monitor_rect(primary_monitor())), 400);
    let desktop = virtual_desktop();
    let middle = centre(recorder.rect);
    let left = axis_of(
        windows::Win32::Foundation::POINT {
            x: middle.x - 80,
            y: middle.y,
        },
        desktop,
    );
    let right = axis_of(
        windows::Win32::Foundation::POINT {
            x: middle.x + 80,
            y: middle.y,
        },
        desktop,
    );
    let finger = |id: u8, (x, y): (u16, u16), down: bool| TouchContact {
        id,
        x,
        y,
        pressure: 1_000,
        down,
        ..TouchContact::default()
    };
    touch
        .report(&TouchState {
            contacts: vec![finger(1, left, true), finger(2, right, true)],
        })
        .expect("both down");
    let downs: Vec<Seen> = recorder
        .pump(REPORT)
        .into_iter()
        .filter(|seen| seen.message == WM_POINTERDOWN && seen.pointer == Some(PT_TOUCH))
        .collect();
    touch
        .report(&TouchState {
            contacts: vec![finger(1, left, false), finger(2, right, false)],
        })
        .expect("both up");
    assert_eq!(
        downs.len(),
        2,
        "two fingers went down, the window saw {downs:?}"
    );
    assert!(
        downs.iter().any(|seen| seen.x < middle.x) && downs.iter().any(|seen| seen.x > middle.x)
    );
}

fn held_for_two_seconds(recorder: &Recorder, mut again: impl FnMut()) -> Vec<Seen> {
    let mut seen = Vec::new();
    for _ in 0..10 {
        again();
        seen.extend(recorder.pump(Duration::from_millis(200)));
    }
    seen
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn a_pen_held_still_and_sent_again_every_200_ms_stays_down() {
    physical_pixels();
    let input = Input::open(Options::default()).expect("input");
    let mut pen = input.user_pen().expect("the Synthetic Pointer pen");
    let recorder = Recorder::at(centre(monitor_rect(primary_monitor())), 300);
    let (x, y) = axis_of(centre(recorder.rect), virtual_desktop());
    let hover = PenState {
        x,
        y,
        in_range: true,
        ..PenState::default()
    };
    let down = PenState {
        down: true,
        pressure: 2_000,
        ..hover
    };
    pen.report(&hover).expect("hover");
    pen.report(&down).expect("down");
    let held = held_for_two_seconds(&recorder, || pen.report(&down).expect("held"));
    assert!(
        held.iter()
            .any(|seen| seen.message == WM_POINTERDOWN && seen.pointer == Some(PT_PEN)),
        "the pen never went down: {held:?}"
    );
    assert!(
        !held.iter().any(|seen| seen.message == WM_POINTERUP),
        "Windows lifted the held pen: {held:?}"
    );
    pen.report(&hover).expect("up");
    assert!(
        recorder
            .wait_for(REPORT, |seen| seen.message == WM_POINTERUP
                && seen.pointer == Some(PT_PEN))
            .is_some()
    );
    pen.report(&PenState::default()).expect("out of range");
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn a_finger_held_still_and_sent_again_every_200_ms_stays_down() {
    physical_pixels();
    let input = Input::open(Options::default()).expect("input");
    let mut touch = input
        .user_touch()
        .expect("the Synthetic Pointer touch screen");
    let recorder = Recorder::at(centre(monitor_rect(primary_monitor())), 300);
    let (x, y) = axis_of(centre(recorder.rect), virtual_desktop());
    let finger = TouchContact {
        id: 1,
        x,
        y,
        pressure: 1_000,
        down: true,
        ..TouchContact::default()
    };
    let state = TouchState {
        contacts: vec![finger],
    };
    let held = held_for_two_seconds(&recorder, || touch.report(&state).expect("held"));
    assert!(
        held.iter()
            .any(|seen| seen.message == WM_POINTERDOWN && seen.pointer == Some(PT_TOUCH)),
        "the finger never went down: {held:?}"
    );
    assert!(
        !held.iter().any(|seen| seen.message == WM_POINTERUP),
        "Windows lifted the held finger: {held:?}"
    );
    touch
        .report(&TouchState {
            contacts: vec![TouchContact {
                down: false,
                ..finger
            }],
        })
        .expect("up");
    assert!(
        recorder
            .wait_for(REPORT, |seen| seen.message == WM_POINTERUP
                && seen.pointer == Some(PT_TOUCH))
            .is_some()
    );
}
