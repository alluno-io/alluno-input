//! Guards every pad profile against Windows.Gaming.Input, which Xbox PC games, GameInput and
//! browsers read Xbox controllers through: each pad the host plugs must show up as a raw game
//! controller, the Xbox ones as gamepads with their buttons, sticks and triggers, and a gamepad's
//! vibration must reach the host. Needs the AllunoVHID bus and a desktop session; run it without
//! administrator rights, as games run, to check the One and Series vibration too.
//! Run: cargo test -p alluno-input-windows --test hw_wgi -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "windows")]

use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use alluno_input_core::{GamepadOutput, GamepadProfile, GamepadState, Host, Options, buttons};
use alluno_input_windows::Input;
use windows::Foundation::EventHandler;
use windows::Gaming::Input::{Gamepad, GamepadVibration, RawGameController};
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

fn pressed() -> GamepadState {
    GamepadState {
        buttons: buttons::A | buttons::DPAD_UP | buttons::LEFT_SHOULDER | buttons::START,
        left_trigger: 0,
        right_trigger: 255,
        thumb_lx: i16::MAX,
        thumb_ly: 0,
        thumb_rx: 0,
        thumb_ry: i16::MIN,
    }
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
    use windows::Gaming::Input::GamepadButtons;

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
        pad.submit(&pressed()).expect("a pressed report");
        pump(SETTLE);
        if in_front {
            let reading = gamepad.GetCurrentReading().expect("a reading");
            let buttons = GamepadButtons::A
                | GamepadButtons::Menu
                | GamepadButtons::DPadUp
                | GamepadButtons::LeftShoulder;
            if reading.Buttons != buttons
                || reading.LeftThumbstickX < 0.95
                || reading.RightThumbstickY > -0.95
                || reading.RightTrigger < 0.95
            {
                wrong.push(format!("{profile:?}: pressed reads {reading:?}"));
            }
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
