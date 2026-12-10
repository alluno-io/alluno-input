//! Guards src/vhid.rs on a computer with the AllunoVHID bus installed: every pad profile appears to
//! Windows as its own device, its reports reach a HID reader byte for byte and its output reaches the
//! host; Xbox 360, Xbox One and Xbox Series pads take the XInput slots and hear rumble; the bus holds
//! sixteen nodes; and the keyboard, mouse, pen and touch nodes move what they should.
//! Run: cargo test -p alluno-input-windows --test hw_vhid -- --ignored --test-threads=1

#![cfg(target_os = "windows")]

mod common;

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use alluno_input_core::hid::{Identity, PadCodec, pen, touch};
use alluno_input_core::{
    Gamepad, GamepadOutput, GamepadProfile, GamepadState, Host, Key, Keyboard, Mouse, MouseButton,
    Options, Pen, PenState, Touch, TouchContact, TouchState, buttons,
};
use alluno_input_windows::Input;
use alluno_input_windows::vhid::{
    Bus, BusXusbPad, MAX_DEVICES, VhidKeyboard, VhidMouse, VhidPad, VhidPen, VhidTouch,
};
use common::{
    HidHandle, Recorder, Seen, axis_of, centre, hid_matching, hid_paths, monitor_rect, path_of,
    physical_pixels, pointer_devices, primary_monitor, usb_devices_located_at, wait_until,
};
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::UI::Controls::{
    POINTER_DEVICE_TYPE, POINTER_DEVICE_TYPE_EXTERNAL_PEN, POINTER_DEVICE_TYPE_INTEGRATED_PEN,
    POINTER_DEVICE_TYPE_TOUCH,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LSHIFT};
use windows::Win32::UI::Input::XboxController::{
    XINPUT_STATE, XINPUT_VIBRATION, XInputGetState, XInputSetState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, PT_PEN, PT_TOUCH, SetCursorPos, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_POINTERDOWN,
    WM_POINTERUP, WM_POINTERUPDATE,
};

const APPEAR: Duration = Duration::from_secs(10);
const REPORT: Duration = Duration::from_secs(3);
const HOLD: Duration = Duration::from_millis(33);
const BUS_LOCATION: &str = "Alluno Virtual HID Bus";

fn bus() -> Arc<Bus> {
    Arc::new(Bus::connect().expect("the AllunoVHID bus is installed"))
}

fn hid_profiles() -> Vec<GamepadProfile> {
    GamepadProfile::ALL
        .iter()
        .copied()
        .filter(|profile| *profile != GamepadProfile::Xbox360)
        .collect()
}

fn states() -> [GamepadState; 3] {
    [
        GamepadState {
            buttons: buttons::A | buttons::DPAD_UP | buttons::LEFT_SHOULDER,
            left_trigger: 200,
            thumb_lx: 12_000,
            thumb_ly: -8_000,
            ..GamepadState::default()
        },
        GamepadState {
            buttons: buttons::B | buttons::Y | buttons::RIGHT_SHOULDER,
            right_trigger: 90,
            thumb_rx: -30_000,
            thumb_ry: 25_000,
            ..GamepadState::default()
        },
        GamepadState::default(),
    ]
}

fn outputs(pad: &mut dyn Gamepad) -> Receiver<GamepadOutput> {
    let (sender, receiver) = channel();
    pad.on_output(Box::new(move |output| {
        let _ = sender.send(output);
    }))
    .expect("the pad takes an output sink");
    receiver
}

fn heard(receiver: &Receiver<GamepadOutput>, wanted: &GamepadOutput) -> bool {
    let deadline = std::time::Instant::now() + REPORT;
    while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
        match receiver.recv_timeout(left) {
            Ok(output) if &output == wanted => return true,
            Ok(_) => continue,
            Err(_) => return false,
        }
    }
    false
}

fn plug_and_open(profile: GamepadProfile) -> (VhidPad, HidHandle) {
    let identity = PadCodec::new(profile).expect("a HID profile").identity();
    let before = hid_matching(identity.vendor, identity.product);
    let pad = VhidPad::plug(bus(), profile).expect("the pad plugs");
    let mut fresh = None;
    assert!(
        wait_until(APPEAR, || {
            fresh = hid_matching(identity.vendor, identity.product)
                .into_iter()
                .find(|device| !before.contains(device));
            fresh.is_some()
        }),
        "{profile:?} ({:04x}:{:04x}) never appeared to Windows",
        identity.vendor,
        identity.product
    );
    let handle =
        HidHandle::open(&fresh.expect("found").path).expect("the pad's HID interface opens");
    (pad, handle)
}

/// The bus's INF never put Windows' Virtual HID Framework under it, so every plug failed with
/// Incorrect function and no pad, pen or touch screen ever appeared.
#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn regression_every_pad_profile_appears_as_its_own_device_and_leaves_when_unplugged() {
    for profile in hid_profiles() {
        let identity = PadCodec::new(profile).expect("a HID profile").identity();
        let before = hid_matching(identity.vendor, identity.product).len();
        let (pad, handle) = plug_and_open(profile);
        assert!(handle.input_len > 0, "{profile:?} reports no input length");
        drop(handle);
        drop(pad);
        assert!(
            wait_until(APPEAR, || hid_matching(identity.vendor, identity.product)
                .len()
                == before),
            "{profile:?} stayed after it was unplugged"
        );
    }
}

/// An Xbox One or Xbox Series pad is left out: Windows' XInput HID filter takes its reports for
/// XInput, as it does a wired Xbox pad's, so a HID reader reads none of them.
#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn every_pad_report_reaches_a_hid_reader_byte_for_byte() {
    for profile in hid_profiles() {
        let mut mirror = PadCodec::new(profile).expect("a HID profile");
        if mirror.xinput() {
            continue;
        }
        let (mut pad, handle) = plug_and_open(profile);
        for state in states() {
            pad.submit(&state).expect("the pad takes the state");
            let mut expected: Vec<Vec<u8>> = mirror.follow_up(&state).into_iter().collect();
            expected.push(mirror.encode(&state));
            for report in expected {
                assert!(
                    handle.read_until(REPORT, &report).is_some(),
                    "{profile:?} never delivered {report:02x?} for {state:?}"
                );
            }
        }
    }
}

/// A pad's output thread waited on a bus handle of its own, and the bus answers a slot's waits only
/// on the handle that plugged it, so no rumble, light or player lamp ever reached the host.
#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn regression_a_dualshock_4_hears_rumble_and_its_light_bar() {
    let (mut pad, handle) = plug_and_open(GamepadProfile::DualShock4);
    let received = outputs(&mut pad);
    handle
        .write(&[0x05, 0x03, 0x00, 0x00, 0x40, 0x80, 10, 20, 30])
        .expect("the output report is written");
    assert!(heard(
        &received,
        &GamepadOutput::Rumble {
            large: 0x80,
            small: 0x40
        }
    ));
    assert!(heard(
        &received,
        &GamepadOutput::Rgb {
            r: 10,
            g: 20,
            b: 30
        }
    ));
}

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn a_dualsense_hears_rumble_its_player_lamps_and_its_light_bar() {
    let (mut pad, handle) = plug_and_open(GamepadProfile::DualSense);
    let received = outputs(&mut pad);
    let mut report = vec![0u8; 48];
    report[0] = 0x02;
    report[1] = 0x03;
    report[2] = 0x14;
    report[3] = 0x40;
    report[4] = 0x80;
    report[44] = 0x0A;
    report[45..48].copy_from_slice(&[40, 50, 60]);
    handle.write(&report).expect("the output report is written");
    assert!(heard(
        &received,
        &GamepadOutput::Rumble {
            large: 0x80,
            small: 0x40
        }
    ));
    assert!(heard(&received, &GamepadOutput::PlayerLed(2)));
    assert!(heard(
        &received,
        &GamepadOutput::Rgb {
            r: 40,
            g: 50,
            b: 60
        }
    ));
}

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn xbox_one_and_series_pads_hear_rumble() {
    for profile in [GamepadProfile::XboxOne, GamepadProfile::XboxSeries] {
        let (mut pad, handle) = plug_and_open(profile);
        let received = outputs(&mut pad);
        handle
            .write(&[0x03, 0x03, 0, 0, 50, 25, 0xFF, 0, 0])
            .expect("the output report is written");
        assert!(
            heard(
                &received,
                &GamepadOutput::Rumble {
                    large: 127,
                    small: 63
                }
            ),
            "{profile:?} never heard rumble"
        );
    }
}

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn a_switch_pro_answers_a_subcommand_and_lights_its_player_lamps() {
    let (mut pad, handle) = plug_and_open(GamepadProfile::SwitchPro);
    let received = outputs(&mut pad);
    let mut request = vec![0u8; 12];
    request[0] = 0x01;
    request[10] = 0x30;
    request[11] = 0x03;
    handle.write(&request).expect("the subcommand is written");
    assert!(heard(&received, &GamepadOutput::PlayerLed(2)));
    let reply = handle
        .read_until(REPORT, &[0x21])
        .expect("the pad answers the subcommand");
    assert_eq!(
        (reply[13], reply[14]),
        (0x80, 0x30),
        "the answer acknowledges 0x30"
    );
}

fn xinput_free_slots() -> Vec<u32> {
    (0..4)
        .filter(|slot| {
            let mut state = XINPUT_STATE::default();
            unsafe { XInputGetState(*slot, &mut state) != 0 }
        })
        .collect()
}

fn xinput_state(slot: u32) -> Option<XINPUT_STATE> {
    let mut state = XINPUT_STATE::default();
    (unsafe { XInputGetState(slot, &mut state) } == 0).then_some(state)
}

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn xbox_360_pads_fill_the_xinput_slots_and_read_back_their_state() {
    let free = xinput_free_slots();
    assert!(
        !free.is_empty(),
        "every XInput slot is taken before the test"
    );
    let bus = bus();
    let mut pads: Vec<BusXusbPad> = free
        .iter()
        .map(|_| BusXusbPad::plug(bus.clone()).expect("the pad plugs"))
        .collect();
    let mut slots: Vec<u32> = pads
        .iter_mut()
        .map(|pad| u32::from(pad.slot().expect("xusb22 gave the pad a player lamp")))
        .collect();
    slots.sort_unstable();
    assert_eq!(slots, free, "each pad took one free XInput slot");

    for (index, pad) in pads.iter_mut().enumerate() {
        let lx = 1_000 * (index as i16 + 1);
        let state = GamepadState {
            buttons: buttons::A | buttons::RIGHT_SHOULDER,
            left_trigger: 77,
            thumb_lx: lx,
            thumb_ry: -lx,
            ..GamepadState::default()
        };
        pad.submit(&state).expect("the pad takes the state");
        let slot = u32::from(pad.slot().expect("a slot"));
        assert!(
            wait_until(REPORT, || xinput_state(slot).is_some_and(|read| {
                read.Gamepad.wButtons.0 == state.buttons
                    && read.Gamepad.bLeftTrigger == 77
                    && read.Gamepad.sThumbLX == lx
                    && read.Gamepad.sThumbRY == -lx
            })),
            "slot {slot} never read back {state:?}"
        );
    }

    let mut fifth = BusXusbPad::plug(bus).expect("a pad beyond the slots still plugs");
    assert_eq!(
        fifth.slot(),
        None,
        "a pad beyond the four slots has no player lamp"
    );
}

/// The USB devices under the bus once a pad an earlier test unplugged has finished leaving.
fn settled_usb_devices() -> usize {
    let mut last = usb_devices_located_at(BUS_LOCATION);
    wait_until(APPEAR, || {
        std::thread::sleep(Duration::from_millis(300));
        let now = usb_devices_located_at(BUS_LOCATION);
        std::mem::replace(&mut last, now) == now
    });
    last
}
/// The host plugged every Xbox 360 pad into ViGEmBus, so a computer with only Alluno's own
/// drivers had no Xbox 360 pad at all.
#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn regression_the_host_plugs_an_xbox_360_pad_on_the_alluno_bus() {
    assert!(
        !xinput_free_slots().is_empty(),
        "every XInput slot is taken before the test"
    );
    let before = settled_usb_devices();
    let input = Input::open(Options::default()).expect("the host opens");
    let mut pad = input
        .gamepad(GamepadProfile::Xbox360)
        .expect("an Xbox 360 pad plugs");
    assert!(
        wait_until(APPEAR, || usb_devices_located_at(BUS_LOCATION)
            == before + 1),
        "the pad is a child of the Alluno bus"
    );
    let slot = u32::from(pad.slot().expect("xusb22 gave the pad a player lamp"));
    let state = GamepadState {
        buttons: buttons::B,
        right_trigger: 33,
        ..GamepadState::default()
    };
    pad.submit(&state).expect("the pad takes the state");
    assert!(
        wait_until(REPORT, || xinput_state(slot).is_some_and(|read| {
            read.Gamepad.wButtons.0 == buttons::B && read.Gamepad.bRightTrigger == 33
        })),
        "slot {slot} never read back {state:?}"
    );
}

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn an_xbox_360_pad_hears_rumble_from_xinput() {
    assert!(
        !xinput_free_slots().is_empty(),
        "every XInput slot is taken before the test"
    );
    let mut pad = BusXusbPad::plug(bus()).expect("the pad plugs");
    let slot = u32::from(pad.slot().expect("xusb22 gave the pad a player lamp"));
    assert!(
        wait_until(REPORT, || xinput_state(slot).is_some()),
        "XInput never connected slot {slot}"
    );
    let received = outputs(&mut pad);
    let vibration = XINPUT_VIBRATION {
        wLeftMotorSpeed: 0x8000,
        wRightMotorSpeed: 0x4000,
    };
    assert_eq!(unsafe { XInputSetState(slot, &vibration) }, 0);
    assert!(heard(
        &received,
        &GamepadOutput::Rumble {
            large: 0x80,
            small: 0x40
        }
    ));
}
/// An Xbox One or Xbox Series pad on the bus was a HID node Windows' XInput HID filter never bound
/// to, so a game that reads controllers through XInput did not see it. The node now carries the
/// XInput HID hardware ids: the pad takes an XInput slot, reads back its state, which the guide
/// report sent beside it must not clear, and hears rumble.
#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn regression_xbox_one_and_series_pads_take_an_xinput_slot_and_hear_its_rumble() {
    let state = GamepadState {
        buttons: buttons::A | buttons::LEFT_SHOULDER,
        left_trigger: 255,
        thumb_lx: 32_767,
        ..GamepadState::default()
    };
    let reads_back = |slot: u32| {
        xinput_state(slot).is_some_and(|read| {
            read.Gamepad.wButtons.0 == state.buttons
                && read.Gamepad.bLeftTrigger == 255
                && read.Gamepad.sThumbLX == 32_767
        })
    };
    for profile in [GamepadProfile::XboxOne, GamepadProfile::XboxSeries] {
        assert!(
            !xinput_free_slots().is_empty(),
            "every XInput slot is taken before the test"
        );
        let mut pad = VhidPad::plug(bus(), profile).expect("the pad plugs");
        let mut slot = None;
        assert!(
            wait_until(APPEAR, || {
                pad.submit(&state).expect("the pad takes the state");
                slot = (0..4).find(|slot| reads_back(*slot));
                slot.is_some()
            }),
            "{profile:?} never read back {state:?} in an XInput slot"
        );
        let slot = slot.expect("found");
        let received = outputs(&mut pad);
        let vibration = XINPUT_VIBRATION {
            wLeftMotorSpeed: 0x8000,
            wRightMotorSpeed: 0x4000,
        };
        assert_eq!(unsafe { XInputSetState(slot, &vibration) }, 0);
        assert!(
            heard(
                &received,
                &GamepadOutput::Rumble {
                    large: 127,
                    small: 63
                }
            ),
            "{profile:?} never heard XInput's rumble"
        );
        drop(pad);
        assert!(
            wait_until(APPEAR, || !reads_back(slot)),
            "{profile:?} kept slot {slot} after it was unplugged"
        );
    }
}
#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn the_bus_holds_sixteen_nodes_and_refuses_a_seventeenth() {
    let identity = PadCodec::new(GamepadProfile::GenericHid)
        .expect("a HID profile")
        .identity();
    let before = hid_matching(identity.vendor, identity.product).len();
    let bus = bus();
    let pads: Vec<VhidPad> = (0..MAX_DEVICES)
        .map(|n| {
            VhidPad::plug(bus.clone(), GamepadProfile::GenericHid)
                .unwrap_or_else(|e| panic!("node {n} plugs: {e}"))
        })
        .collect();
    assert!(
        wait_until(APPEAR * 2, || hid_matching(
            identity.vendor,
            identity.product
        )
        .len()
            == before + MAX_DEVICES),
        "Windows never listed all {MAX_DEVICES} nodes"
    );
    assert!(
        VhidPad::plug(bus, GamepadProfile::GenericHid).is_err(),
        "a node beyond the bus's sixteen is refused"
    );
    drop(pads);
    assert!(
        wait_until(APPEAR * 2, || hid_matching(
            identity.vendor,
            identity.product
        )
        .len()
            == before),
        "the nodes stayed after they were unplugged"
    );
}

/// The bus told VHF its device name's length without the closing null, which VHF counts, so every
/// pad's name lost its last digit and the second pad alive at once took the first one's name: PnP
/// stopped the computer on the duplicate.
#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn regression_pads_alive_together_take_distinct_device_names() {
    let identity = PadCodec::new(GamepadProfile::GenericHid)
        .expect("a HID profile")
        .identity();
    let before = hid_matching(identity.vendor, identity.product).len();
    let bus = bus();
    let pads: Vec<VhidPad> = (0..12)
        .map(|n| {
            VhidPad::plug(bus.clone(), GamepadProfile::GenericHid)
                .unwrap_or_else(|e| panic!("pad {n} plugs: {e}"))
        })
        .collect();
    assert!(
        wait_until(APPEAR * 2, || hid_matching(
            identity.vendor,
            identity.product
        )
        .len()
            == before + 12),
        "Windows never listed all twelve pads"
    );
    drop(pads);
    assert!(
        wait_until(APPEAR * 2, || hid_matching(
            identity.vendor,
            identity.product
        )
        .len()
            == before),
        "the pads stayed after they were unplugged"
    );
}

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn a_pad_unplugged_and_plugged_again_at_once_comes_back() {
    let identity = PadCodec::new(GamepadProfile::GenericHid)
        .expect("a HID profile")
        .identity();
    let before = hid_matching(identity.vendor, identity.product).len();
    let bus = bus();
    for round in 0..20 {
        let pad = VhidPad::plug(bus.clone(), GamepadProfile::GenericHid)
            .unwrap_or_else(|e| panic!("round {round} plugs: {e}"));
        drop(pad);
    }
    let pad = VhidPad::plug(bus, GamepadProfile::GenericHid).expect("the last pad plugs");
    assert!(
        wait_until(APPEAR, || hid_matching(identity.vendor, identity.product)
            .len()
            > before),
        "the pad plugged after the burst never appeared"
    );
    drop(pad);
    assert!(
        wait_until(APPEAR * 2, || hid_matching(
            identity.vendor,
            identity.product
        )
        .len()
            == before),
        "the burst's pads stayed after they were unplugged"
    );
}

fn shift_down() -> bool {
    unsafe { GetAsyncKeyState(i32::from(VK_LSHIFT.0)) as u16 & 0x8000 != 0 }
}

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn the_bus_keyboard_presses_and_releases_a_key() {
    let mut keyboard = VhidKeyboard::plug(bus()).expect("the keyboard plugs");
    std::thread::sleep(Duration::from_secs(2));
    keyboard.key(Key::ShiftLeft, true).expect("press");
    assert!(
        wait_until(REPORT, shift_down),
        "Windows never saw Left Shift go down"
    );
    keyboard.key(Key::ShiftLeft, false).expect("release");
    assert!(
        wait_until(REPORT, || !shift_down()),
        "Windows never saw Left Shift come up"
    );
}

fn cursor() -> POINT {
    let mut point = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut point);
    }
    point
}

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn the_bus_mouse_moves_the_cursor_and_clicks_where_it_is() {
    physical_pixels();
    let mut mouse = VhidMouse::plug(bus()).expect("the mouse plugs");
    std::thread::sleep(Duration::from_secs(2));
    let recorder = Recorder::at(centre(monitor_rect(primary_monitor())), 300);
    let middle = centre(recorder.rect);
    unsafe {
        let _ = SetCursorPos(middle.x - 60, middle.y);
    }
    let start = cursor();
    mouse.move_rel(40, 0).expect("relative move");
    assert!(
        wait_until(REPORT, || cursor().x > start.x),
        "the cursor never moved right from {start:?}"
    );
    mouse.button(MouseButton::Left, true).expect("press");
    mouse.button(MouseButton::Left, false).expect("release");
    assert!(
        recorder
            .wait_for(REPORT, |seen| seen.message == WM_LBUTTONDOWN)
            .is_some()
    );
    assert!(
        recorder
            .wait_for(REPORT, |seen| seen.message == WM_LBUTTONUP)
            .is_some()
    );
}

fn alluno_pointer_display(kinds: &[POINTER_DEVICE_TYPE], identity: Identity) -> RECT {
    let mut device = None;
    assert!(
        wait_until(APPEAR, || {
            let ours = hid_paths(identity.vendor, identity.product);
            device = pointer_devices().into_iter().find(|device| {
                kinds.contains(&device.pointerDeviceType) && ours.contains(&path_of(device))
            });
            device.is_some()
        }),
        "Windows never listed the Alluno {kinds:?} device: {:?}",
        pointer_devices()
            .iter()
            .map(|device| (device.pointerDeviceType, path_of(device)))
            .collect::<Vec<_>>()
    );
    monitor_rect(device.expect("found").monitor)
}

fn lands_near(recorder: &Recorder, display: RECT, seen: &Seen) -> bool {
    let slack = (display.right - display.left) / 50;
    let middle = centre(recorder.rect);
    (seen.x - middle.x).abs() <= slack && (seen.y - middle.y).abs() <= slack
}

fn held_for_two_seconds(recorder: &Recorder, mut again: impl FnMut()) -> Vec<Seen> {
    let mut seen = Vec::new();
    for _ in 0..60 {
        again();
        seen.extend(recorder.pump(HOLD));
    }
    seen
}

const PENS: [POINTER_DEVICE_TYPE; 2] = [
    POINTER_DEVICE_TYPE_INTEGRATED_PEN,
    POINTER_DEVICE_TYPE_EXTERNAL_PEN,
];

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn the_bus_pen_hovers_taps_and_lifts_where_its_display_maps_it() {
    physical_pixels();
    let mut pen = VhidPen::plug(bus()).expect("the pen plugs");
    let display = alluno_pointer_display(&PENS, pen::IDENTITY);
    let recorder = Recorder::at(centre(display), 300);
    let (x, y) = axis_of(centre(recorder.rect), display);
    let hover = PenState {
        x,
        y,
        in_range: true,
        ..PenState::default()
    };
    pen.report(&hover).expect("hover");
    let hovered = recorder
        .wait_for(REPORT, |seen| {
            seen.message == WM_POINTERUPDATE && seen.pointer == Some(PT_PEN)
        })
        .expect("the hover reached the window under it");
    assert!(
        lands_near(&recorder, display, &hovered),
        "the pen hovered at {hovered:?}, off the window's centre"
    );
    pen.report(&PenState {
        down: true,
        pressure: 2_000,
        ..hover
    })
    .expect("down");
    let mut seen = recorder.pump(Duration::from_millis(100));
    pen.report(&hover).expect("up");
    seen.extend(recorder.pump(REPORT));
    pen.report(&PenState::default()).expect("out of range");
    assert!(
        seen.iter()
            .any(|seen| seen.message == WM_POINTERDOWN && seen.pointer == Some(PT_PEN)),
        "the pen never went down: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|seen| seen.message == WM_POINTERUP && seen.pointer == Some(PT_PEN)),
        "the pen never lifted: {seen:?}"
    );
}

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn a_bus_pen_held_still_and_sent_again_every_33_ms_stays_down() {
    physical_pixels();
    let mut pen = VhidPen::plug(bus()).expect("the pen plugs");
    let display = alluno_pointer_display(&PENS, pen::IDENTITY);
    let recorder = Recorder::at(centre(display), 300);
    let (x, y) = axis_of(centre(recorder.rect), display);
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
    pen.report(&hover).expect("up");
    let lifted = recorder.pump(REPORT);
    pen.report(&PenState::default()).expect("out of range");
    assert!(
        held.iter()
            .any(|seen| seen.message == WM_POINTERDOWN && seen.pointer == Some(PT_PEN)),
        "the pen never went down: {held:?}"
    );
    assert!(
        !held.iter().any(|seen| seen.message == WM_POINTERUP),
        "Windows lifted the held pen: {held:?}"
    );
    assert!(
        lifted
            .iter()
            .any(|seen| seen.message == WM_POINTERUP && seen.pointer == Some(PT_PEN)),
        "the pen never lifted: {lifted:?}"
    );
}

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn the_bus_touch_screen_taps_where_its_display_maps_it() {
    physical_pixels();
    let mut touch = VhidTouch::plug(bus()).expect("the touch screen plugs");
    let display = alluno_pointer_display(&[POINTER_DEVICE_TYPE_TOUCH], touch::IDENTITY);
    let recorder = Recorder::at(centre(display), 300);
    let (x, y) = axis_of(centre(recorder.rect), display);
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
        lands_near(&recorder, display, landed),
        "the finger landed at {landed:?}, off the window's centre"
    );
    assert!(
        seen.iter()
            .any(|seen| seen.message == WM_POINTERUP && seen.pointer == Some(PT_TOUCH)),
        "the finger never lifted: {seen:?}"
    );
}

#[test]
#[ignore = "requires the AllunoVHID bus installed"]
fn a_finger_on_the_bus_touch_screen_held_and_sent_again_every_33_ms_stays_down() {
    physical_pixels();
    let mut touch = VhidTouch::plug(bus()).expect("the touch screen plugs");
    let display = alluno_pointer_display(&[POINTER_DEVICE_TYPE_TOUCH], touch::IDENTITY);
    let recorder = Recorder::at(centre(display), 300);
    let (x, y) = axis_of(centre(recorder.rect), display);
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
    touch
        .report(&TouchState {
            contacts: vec![TouchContact {
                down: false,
                ..finger
            }],
        })
        .expect("up");
    let lifted = recorder.pump(REPORT);
    assert!(
        held.iter()
            .any(|seen| seen.message == WM_POINTERDOWN && seen.pointer == Some(PT_TOUCH)),
        "the finger never went down: {held:?}"
    );
    assert!(
        !held.iter().any(|seen| seen.message == WM_POINTERUP),
        "Windows lifted the held finger: {held:?}"
    );
    assert!(
        lifted
            .iter()
            .any(|seen| seen.message == WM_POINTERUP && seen.pointer == Some(PT_TOUCH)),
        "the finger never lifted: {lifted:?}"
    );
}
