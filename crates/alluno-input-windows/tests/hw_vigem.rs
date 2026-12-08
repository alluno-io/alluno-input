//! Guards src/vigem.rs on a computer with ViGEmBus installed, and the AllunoVHID bus beside it: a
//! ViGEmBus Xbox 360 pad reads back through XInput and hears rumble, a ViGEmBus DualShock 4 reports
//! to a HID reader and hears rumble, a pad keeps the state sent to it as soon as it is ready, Xbox
//! 360 pads of both buses take their own XInput slots, and the host plugs a DualShock 4 on the
//! AllunoVHID bus when both buses are installed.
//! Run: cargo test -p alluno-input-windows --test hw_vigem -- --ignored --test-threads=1

#![cfg(target_os = "windows")]

mod common;

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use alluno_input_core::hid::PadCodec;
use alluno_input_core::{Gamepad, GamepadProfile, GamepadState, Host, Options, buttons};
use alluno_input_windows::Input;
use alluno_input_windows::vhid::{Bus, BusXusbPad};
use alluno_input_windows::vigem::{Ds4Target, GamepadBus, XusbTarget};
use common::{HidHandle, hid_matching, wait_until};
use windows::Win32::UI::Input::XboxController::{
    XINPUT_STATE, XINPUT_VIBRATION, XInputGetState, XInputSetState,
};

const APPEAR: Duration = Duration::from_secs(10);
const REPORT: Duration = Duration::from_secs(3);
const VIGEM_DS4: (u16, u16) = (0x054C, 0x05C4);

fn vigem() -> Arc<GamepadBus> {
    Arc::new(GamepadBus::connect().expect("ViGEmBus is installed"))
}

fn xinput_state(slot: u32) -> Option<XINPUT_STATE> {
    let mut state = XINPUT_STATE::default();
    (unsafe { XInputGetState(slot, &mut state) } == 0).then_some(state)
}

fn free_slots() -> usize {
    (0..4).filter(|slot| xinput_state(*slot).is_none()).count()
}

fn reads_back(slot: u32, state: &GamepadState) -> bool {
    wait_until(REPORT, || {
        xinput_state(slot).is_some_and(|read| {
            read.Gamepad.wButtons.0 == state.buttons
                && read.Gamepad.bLeftTrigger == state.left_trigger
                && read.Gamepad.sThumbLY == state.thumb_ly
        })
    })
}

fn heard_motors(receiver: &Receiver<(u8, u8)>, large: u8, small: u8) -> bool {
    let deadline = Instant::now() + REPORT;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match receiver.recv_timeout(left) {
            Ok(motors) if motors == (large, small) => return true,
            Ok(_) => continue,
            Err(_) => return false,
        }
    }
    false
}

#[test]
#[ignore = "requires ViGEmBus installed"]
fn a_vigembus_xbox_360_pad_reads_back_through_xinput_and_hears_rumble() {
    assert!(
        free_slots() > 0,
        "every XInput slot is taken before the test"
    );
    let mut pad = XusbTarget::plugin(vigem()).expect("the pad plugs");
    pad.wait_ready().expect("the pad is ready");
    let slot = pad.get_user_index().expect("the pad has an XInput slot");
    let (sender, receiver) = channel();
    pad.spawn_notification(move |notification| {
        let _ = sender.send((notification.large_motor, notification.small_motor));
    })
    .expect("the pad takes a notification sink");

    let state = GamepadState {
        buttons: buttons::X,
        left_trigger: 55,
        thumb_ly: 9_000,
        ..GamepadState::default()
    };
    pad.update(&state).expect("the pad takes the state");
    assert!(
        reads_back(slot, &state),
        "slot {slot} never read back {state:?}"
    );

    let vibration = XINPUT_VIBRATION {
        wLeftMotorSpeed: 0x8000,
        wRightMotorSpeed: 0x4000,
    };
    assert_eq!(unsafe { XInputSetState(slot, &vibration) }, 0);
    assert!(
        heard_motors(&receiver, 0x80, 0x40),
        "the pad never heard rumble"
    );
}

#[test]
#[ignore = "requires ViGEmBus installed"]
fn a_vigembus_dualshock_4_reports_to_a_hid_reader_and_hears_rumble() {
    let before = hid_matching(VIGEM_DS4.0, VIGEM_DS4.1);
    let mut pad = Ds4Target::plugin(vigem()).expect("the pad plugs");
    pad.wait_ready().expect("the pad is ready");
    let mut fresh = None;
    assert!(
        wait_until(APPEAR, || {
            fresh = hid_matching(VIGEM_DS4.0, VIGEM_DS4.1)
                .into_iter()
                .find(|device| !before.contains(device));
            fresh.is_some()
        }),
        "the ViGEmBus DualShock 4 never appeared to Windows"
    );
    let handle =
        HidHandle::open(&fresh.expect("found").path).expect("the pad's HID interface opens");
    let (sender, receiver) = channel();
    pad.spawn_notification(move |notification| {
        let _ = sender.send((notification.large_motor, notification.small_motor));
    })
    .expect("the pad takes a notification sink");

    pad.update(&GamepadState {
        buttons: buttons::A,
        left_trigger: 99,
        ..GamepadState::default()
    })
    .expect("the pad takes the state");
    let deadline = Instant::now() + REPORT;
    let mut cross = false;
    while !cross && Instant::now() < deadline {
        cross = handle
            .read(Duration::from_millis(200))
            .is_some_and(|report| report[0] == 0x01 && report[5] & 0x20 != 0 && report[8] == 99);
    }
    assert!(cross, "the reader never saw Cross and the left trigger");

    handle
        .write(&[0x05, 0xFF, 0x00, 0x00, 0x40, 0x80, 10, 20, 30])
        .expect("the output report is written");
    assert!(
        heard_motors(&receiver, 0x80, 0x40),
        "the pad never heard rumble"
    );
}

const CYCLES: u8 = 10;

fn first_state(cycle: u8) -> GamepadState {
    GamepadState {
        buttons: buttons::A,
        left_trigger: 100 + cycle,
        thumb_ly: 1_000 + i16::from(cycle),
        ..GamepadState::default()
    }
}

/// ViGEmBus drops a report that arrives before xusb22 has a read waiting, which is the moment right
/// after a pad is ready, and answers "no more entries", so a pad's first state was refused.
#[test]
#[ignore = "requires ViGEmBus installed"]
fn regression_a_vigembus_xbox_360_pad_keeps_the_state_sent_as_soon_as_it_is_ready() {
    for cycle in 0..CYCLES {
        assert!(
            free_slots() > 0,
            "every XInput slot is taken before the test"
        );
        let mut pad = XusbTarget::plugin(vigem()).expect("the pad plugs");
        pad.wait_ready().expect("the pad is ready");
        let state = first_state(cycle);
        pad.update(&state).expect("the pad takes its first state");
        assert!(
            wait_until(APPEAR, || (0..4).any(|slot| xinput_state(slot)
                .is_some_and(|read| {
                    read.Gamepad.bLeftTrigger == state.left_trigger
                        && read.Gamepad.sThumbLY == state.thumb_ly
                }))),
            "cycle {cycle}: XInput never read the first state {state:?}"
        );
    }
}

/// The same drop on a ViGEmBus DualShock 4 was answered as success, so its first state was lost
/// without a word.
#[test]
#[ignore = "requires ViGEmBus installed"]
fn regression_a_vigembus_dualshock_4_keeps_the_state_sent_as_soon_as_it_is_ready() {
    for cycle in 0..CYCLES {
        let before = hid_matching(VIGEM_DS4.0, VIGEM_DS4.1);
        let mut pad = Ds4Target::plugin(vigem()).expect("the pad plugs");
        pad.wait_ready().expect("the pad is ready");
        let state = first_state(cycle);
        pad.update(&state).expect("the pad takes its first state");
        let mut fresh = None;
        assert!(
            wait_until(APPEAR, || {
                fresh = hid_matching(VIGEM_DS4.0, VIGEM_DS4.1)
                    .into_iter()
                    .find(|device| !before.contains(device));
                fresh.is_some()
            }),
            "the ViGEmBus DualShock 4 never appeared to Windows"
        );
        let handle =
            HidHandle::open(&fresh.expect("found").path).expect("the pad's HID interface opens");
        let deadline = Instant::now() + REPORT;
        let mut seen = false;
        while !seen && Instant::now() < deadline {
            seen = handle
                .read(Duration::from_millis(200))
                .is_some_and(|report| report[5] & 0x20 != 0 && report[8] == state.left_trigger);
        }
        assert!(seen, "cycle {cycle}: the reader never saw the first state");
    }
}

/// ViGEmBus answers its own pad's user index from the lamp packets it caches, which named slot 0
/// for a pad XInput holds in slot 1 beside an Alluno pad, so each pad is found by what it reports.
#[test]
#[ignore = "requires ViGEmBus and the AllunoVHID bus installed"]
fn xbox_360_pads_of_both_buses_take_their_own_xinput_slots() {
    assert!(free_slots() >= 2, "two XInput slots are needed");
    let mut ours = BusXusbPad::plug(Arc::new(Bus::connect().expect("the AllunoVHID bus")))
        .expect("the Alluno pad plugs");
    let ours_slot = u32::from(
        ours.slot()
            .expect("xusb22 gave the Alluno pad a player lamp"),
    );
    let mut theirs = XusbTarget::plugin(vigem()).expect("the ViGEmBus pad plugs");
    theirs.wait_ready().expect("the ViGEmBus pad is ready");

    let mine = GamepadState {
        buttons: buttons::A,
        left_trigger: 11,
        thumb_ly: 1_000,
        ..GamepadState::default()
    };
    let other = GamepadState {
        buttons: buttons::B,
        left_trigger: 22,
        thumb_ly: -2_000,
        ..GamepadState::default()
    };
    ours.submit(&mine).expect("the Alluno pad takes the state");
    theirs
        .update(&other)
        .expect("the ViGEmBus pad takes the state");
    assert!(
        reads_back(ours_slot, &mine),
        "the Alluno pad reads back in the slot its lamp names"
    );
    assert!(
        (0..4).any(|slot| slot != ours_slot && reads_back(slot, &other)),
        "the ViGEmBus pad reads back in a slot of its own"
    );
}

#[test]
#[ignore = "requires ViGEmBus and the AllunoVHID bus installed"]
fn the_host_plugs_a_dualshock_4_on_the_alluno_bus_when_both_buses_are_installed() {
    let ours = PadCodec::new(GamepadProfile::DualShock4)
        .expect("a HID profile")
        .identity();
    let alluno = hid_matching(ours.vendor, ours.product).len();
    let vigembus = hid_matching(VIGEM_DS4.0, VIGEM_DS4.1).len();
    let input = Input::open(Options::default()).expect("the host opens");
    let _pad = input
        .gamepad(GamepadProfile::DualShock4)
        .expect("a DualShock 4 plugs");
    assert!(
        wait_until(APPEAR, || hid_matching(ours.vendor, ours.product).len()
            == alluno + 1),
        "the DualShock 4 never appeared on the Alluno bus"
    );
    assert_eq!(
        hid_matching(VIGEM_DS4.0, VIGEM_DS4.1).len(),
        vigembus,
        "nothing was plugged into ViGEmBus"
    );
}
