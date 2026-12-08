//! Guards src/vigem.rs on a computer with ViGEmBus installed: a pad keeps the state sent to it as
//! soon as it is ready, which ViGEmBus refuses until the pad's driver has a read waiting.
//! Run: cargo test -p alluno-input-windows --test hw_vigem -- --ignored --test-threads=1

#![cfg(target_os = "windows")]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use alluno_input_core::{GamepadState, buttons};
use alluno_input_windows::vigem::{Ds4Target, GamepadBus, XusbTarget};
use common::{HidHandle, hid_matching, wait_until};
use windows::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};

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
