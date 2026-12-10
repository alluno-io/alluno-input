//! Guards every pad profile against Windows.Gaming.Input, which Xbox PC games, GameInput and
//! browsers read Xbox controllers through: each pad the host plugs must show up as a raw game
//! controller, the Xbox ones as gamepads on which every button, trigger and stick direction,
//! pressed alone, moves only its own button or axis, and a gamepad's vibration must reach the host. Needs the AllunoVHID bus and a desktop session; run it without
//! administrator rights, as games run, to check the One and Series vibration too.
//! Run: cargo test -p alluno-input-windows --test hw_wgi -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "windows")]

mod controls;

use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use alluno_input_core::{GamepadOutput, GamepadProfile, GamepadState, Host, Options, buttons};
use alluno_input_windows::Input;
use controls::{Change, Control, sweep};
use windows::Foundation::EventHandler;
use windows::Gaming::Input::{Gamepad, GamepadButtons, GamepadVibration, RawGameController};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow, MSG,
    PM_REMOVE, PeekMessageW, RegisterClassW, SW_SHOW, SetForegroundWindow, ShowWindow,
    TranslateMessage, WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows::core::w;

const APPEAR: Duration = Duration::from_secs(10);
const SETTLE: Duration = Duration::from_millis(600);

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// A window of this process in the foreground, since Windows.Gaming.Input reads a gamepad only for
/// the app in front.
fn foreground_window() -> HWND {
    unsafe {
        let instance = GetModuleHandleW(None).expect("this module").into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: w!("AllunoPadCheck"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("AllunoPadCheck"),
            w!("Alluno pad check"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            480,
            240,
            None,
            None,
            Some(instance),
            None,
        )
        .expect("a window");
        let _ = ShowWindow(window, SW_SHOW);
        let _ = SetForegroundWindow(window);
        window
    }
}

/// Handles this thread's window messages for `time`.
fn pump(time: Duration) {
    let until = Instant::now() + time;
    while Instant::now() < until {
        let mut message = MSG::default();
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn raw_ids() -> Vec<String> {
    let Ok(list) = RawGameController::RawGameControllers() else {
        return Vec::new();
    };
    (0..list.Size().unwrap_or(0))
        .filter_map(|index| list.GetAt(index).ok())
        .filter_map(|raw| raw.NonRoamableId().ok().map(|id| id.to_string()))
        .collect()
}

fn raw_named(id: &str) -> Option<RawGameController> {
    let list = RawGameController::RawGameControllers().ok()?;
    (0..list.Size().ok()?)
        .filter_map(|index| list.GetAt(index).ok())
        .find(|raw| raw.NonRoamableId().is_ok_and(|own| own == id))
}

const WGI_BUTTONS: [(GamepadButtons, &str); 14] = [
    (GamepadButtons::A, "A"),
    (GamepadButtons::B, "B"),
    (GamepadButtons::X, "X"),
    (GamepadButtons::Y, "Y"),
    (GamepadButtons::LeftShoulder, "left shoulder"),
    (GamepadButtons::RightShoulder, "right shoulder"),
    (GamepadButtons::View, "view"),
    (GamepadButtons::Menu, "menu"),
    (GamepadButtons::LeftThumbstick, "left stick"),
    (GamepadButtons::RightThumbstick, "right stick"),
    (GamepadButtons::DPadUp, "up"),
    (GamepadButtons::DPadDown, "down"),
    (GamepadButtons::DPadLeft, "left"),
    (GamepadButtons::DPadRight, "right"),
];
const WGI_AXES: [&str; 6] = [
    "left x",
    "left y",
    "right x",
    "right y",
    "left trigger",
    "right trigger",
];

/// The buttons a gamepad reads down, and its sticks and triggers in [`WGI_AXES`] order.
fn reading(gamepad: &Gamepad) -> (u32, [f64; 6]) {
    let reading = gamepad.GetCurrentReading().unwrap_or_default();
    (
        reading.Buttons.0,
        [
            reading.LeftThumbstickX,
            reading.LeftThumbstickY,
            reading.RightThumbstickX,
            reading.RightThumbstickY,
            reading.LeftTrigger,
            reading.RightTrigger,
        ],
    )
}

/// What moved between two readings of one gamepad.
fn moved(rest: &(u32, [f64; 6]), now: &(u32, [f64; 6])) -> Change {
    let mut change: Change = Vec::new();
    for (flag, name) in WGI_BUTTONS {
        match (rest.0 & flag.0 != 0, now.0 & flag.0 != 0) {
            (false, true) => change.push((format!("button {name}"), 1)),
            (true, false) => change.push((format!("button {name}"), -1)),
            _ => {}
        }
    }
    for (axis, name) in WGI_AXES.iter().enumerate() {
        let delta = now.1[axis] - rest.1[axis];
        if delta.abs() > 0.5 {
            change.push((format!("axis {name}"), delta.signum() as i8));
        }
    }
    change.sort();
    change
}

/// What a gamepad must read for one control: its button, its trigger, or its stick's axis with y
/// growing upward; the guide button has no place in a reading.
fn wgi_wants(control: Control) -> Option<Change> {
    let one = |name: String, way: i8| Some(vec![(name, way)]);
    let stick = |side: &str, x: i16, y: i16| {
        if x != 0 {
            one(format!("axis {side} x"), x.signum() as i8)
        } else {
            one(format!("axis {side} y"), y.signum() as i8)
        }
    };
    let button = |name: &str| one(format!("button {name}"), 1);
    match control {
        Control::Button(bit) => match bit {
            buttons::A => button("A"),
            buttons::B => button("B"),
            buttons::X => button("X"),
            buttons::Y => button("Y"),
            buttons::LEFT_SHOULDER => button("left shoulder"),
            buttons::RIGHT_SHOULDER => button("right shoulder"),
            buttons::BACK => button("view"),
            buttons::START => button("menu"),
            buttons::LEFT_THUMB => button("left stick"),
            buttons::RIGHT_THUMB => button("right stick"),
            buttons::DPAD_UP => button("up"),
            buttons::DPAD_DOWN => button("down"),
            buttons::DPAD_LEFT => button("left"),
            buttons::DPAD_RIGHT => button("right"),
            _ => Some(Vec::new()),
        },
        Control::LeftTrigger => one("axis left trigger".into(), 1),
        Control::RightTrigger => one("axis right trigger".into(), 1),
        Control::LeftStick(x, y) => stick("left", x, y),
        Control::RightStick(x, y) => stick("right", x, y),
    }
}

/// Every control but the Xbox button, which a Windows.Gaming.Input reading has no place for.
fn without_guide() -> Vec<Control> {
    controls::controls()
        .into_iter()
        .filter(|control| *control != Control::Button(buttons::GUIDE))
        .collect()
}

/// Whether this process runs with administrator rights.
fn elevated() -> bool {
    let mut token = HANDLE::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let mut length = 0u32;
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let read = GetTokenInformation(
            token,
            TokenElevation,
            Some(std::ptr::from_mut(&mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut length,
        );
        let _ = CloseHandle(token);
        read.is_ok() && elevation.TokenIsElevated != 0
    }
}

/// Whether Windows.Gaming.Input takes a profile for a gamepad, and whether a gamepad's vibration
/// reaches the bus: Windows sends this API's vibration to a One or Series pad only from an app
/// without administrator rights, while XInput's reaches it either way.
fn expected(profile: GamepadProfile, elevated: bool) -> (bool, bool) {
    match profile {
        GamepadProfile::Xbox360 => (true, true),
        GamepadProfile::XboxOne | GamepadProfile::XboxSeries => (true, !elevated),
        _ => (false, false),
    }
}

#[test]
#[ignore = "requires the AllunoVHID bus and a desktop session"]
fn every_pad_profile_reaches_windows_gaming_input() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let _raw_added = RawGameController::RawGameControllerAdded(&EventHandler::new(|_, _| Ok(())));
    let _pad_added = Gamepad::GamepadAdded(&EventHandler::new(|_, _| Ok(())));
    let window = foreground_window();
    pump(Duration::from_secs(1));
    let in_front = unsafe { GetForegroundWindow() } == window;
    if !in_front {
        println!("this window is not in front, so gamepad readings go unchecked");
    }
    let elevated = elevated();
    if elevated {
        println!("this process runs as administrator, so One and Series vibration goes unchecked");
    }
    let input = Input::open(Options::default()).expect("the host opens");
    let mut wrong = Vec::new();
    for profile in GamepadProfile::ALL.iter().copied() {
        let (is_gamepad, vibrates) = expected(profile, elevated);
        let before = raw_ids();
        let mut pad = input.gamepad(profile).expect("the profile plugs");
        let (tx, outputs) = channel();
        pad.on_output(Box::new(move |output| {
            let _ = tx.send(output);
        }))
        .expect("the pad takes an output sink");
        pad.submit(&GamepadState::default())
            .expect("a neutral report");
        let until = Instant::now() + APPEAR;
        let mut fresh = Vec::new();
        while Instant::now() < until && fresh.is_empty() {
            pump(Duration::from_millis(200));
            fresh = raw_ids()
                .into_iter()
                .filter(|id| !before.contains(id))
                .collect();
        }
        pump(SETTLE);
        let Some(raw) = fresh.first().and_then(|id| raw_named(id)) else {
            wrong.push(format!("{profile:?}: no raw game controller"));
            continue;
        };
        let gamepad = Gamepad::FromGameController(&raw).ok();
        println!(
            "{profile:?}: {:?} {:04X}:{:04X} gamepad {}",
            raw.DisplayName().map(|n| n.to_string()).unwrap_or_default(),
            raw.HardwareVendorId().unwrap_or(0),
            raw.HardwareProductId().unwrap_or(0),
            gamepad.is_some()
        );
        if gamepad.is_some() != is_gamepad {
            wrong.push(format!(
                "{profile:?}: a gamepad to Windows.Gaming.Input is {}, not {is_gamepad}",
                gamepad.is_some()
            ));
        }
        let Some(gamepad) = gamepad else {
            drop(pad);
            pump(Duration::from_secs(1));
            continue;
        };
        if in_front {
            let rest = reading(&gamepad);
            if rest.0 != 0 || rest.1.iter().any(|axis| axis.abs() > 0.1) {
                wrong.push(format!("{profile:?}: at rest {rest:?}"));
            }
            let (_, lines) = sweep(
                &without_guide(),
                |state| pad.submit(state).expect("a report"),
                || {
                    pump(Duration::from_millis(20));
                    moved(&rest, &reading(&gamepad))
                },
                wgi_wants,
            );
            wrong.extend(lines.into_iter().map(|line| format!("{profile:?}: {line}")));
        }
        pad.submit(&GamepadState::default())
            .expect("a neutral report");
        pump(SETTLE);
        let _ = outputs.try_iter().count();
        for _ in 0..20 {
            let _ = gamepad.SetVibration(GamepadVibration {
                LeftMotor: 1.0,
                RightMotor: 0.5,
                LeftTrigger: 0.0,
                RightTrigger: 0.0,
            });
            let _ = gamepad.GetCurrentReading();
            pump(Duration::from_millis(50));
        }
        let _ = gamepad.SetVibration(GamepadVibration::default());
        let heard: Vec<_> = outputs.try_iter().collect();
        let rumbled = heard.iter().any(|output| {
            matches!(output, GamepadOutput::Rumble { large: 255, small } if (127..=128).contains(small))
        });
        println!("   vibration: {heard:?}");
        if vibrates && !rumbled {
            wrong.push(format!("{profile:?}: the vibration arrived as {heard:?}"));
        }
        drop(pad);
        pump(Duration::from_secs(1));
    }
    assert!(
        wrong.is_empty(),
        "{}",
        wrong.join(
            "
"
        )
    );
}
