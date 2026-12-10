//! Guards every pad profile against SDL, the library most games and Steam read controllers
//! through: each pad the host plugs must reach SDL as the controller it claims to be, every button,
//! trigger and stick direction, pressed alone, must move exactly the button or axis SDL maps to its
//! place, and SDL's rumble, light bar and player lights must reach the host. Needs the AllunoVHID
//! bus, SDL3.dll at `SDL3_DLL` and the Xbox Game Bar's controller button off, as the Game Bar takes
//! the controllers while it is open; run it after the checks that need their window in front, as
//! the Xbox button can also bring up Steam's Big Picture.
//! Run: cargo test -p alluno-input-windows --test hw_sdl -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "windows")]

mod controls;

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use alluno_input_core::{GamepadOutput, GamepadProfile, GamepadState, Host, Options, buttons};
use alluno_input_windows::Input;
use controls::{Change, Control, sweep};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{HSTRING, PCSTR};

const APPEAR: Duration = Duration::from_secs(10);
const SETTLE: Duration = Duration::from_millis(600);

const GAMEPAD_INIT: u32 = 0x0000_2000;
const BUTTON_NAMES: [&str; 15] = [
    "south",
    "east",
    "west",
    "north",
    "back",
    "guide",
    "start",
    "left stick",
    "right stick",
    "left shoulder",
    "right shoulder",
    "up",
    "down",
    "left",
    "right",
];
const AXIS_NAMES: [&str; 6] = [
    "left x",
    "left y",
    "right x",
    "right y",
    "left trigger",
    "right trigger",
];
const TYPE_NAMES: [&str; 13] = [
    "unknown",
    "standard",
    "xbox 360",
    "xbox one",
    "ps3",
    "ps4",
    "ps5",
    "switch pro",
    "joy-con left",
    "joy-con right",
    "joy-con pair",
    "gamecube",
    "steam",
];

type JoystickId = u32;
type GamepadHandle = *mut c_void;

/// The few SDL3 entry points the checks call, loaded from `SDL3_DLL`.
struct Sdl {
    _module: HMODULE,
    pump_events: unsafe extern "C" fn(),
    update_gamepads: unsafe extern "C" fn(),
    joysticks: unsafe extern "C" fn(*mut c_int) -> *mut JoystickId,
    free: unsafe extern "C" fn(*mut c_void),
    is_gamepad: unsafe extern "C" fn(JoystickId) -> bool,
    name_for_id: unsafe extern "C" fn(JoystickId) -> *const c_char,
    path_for_id: unsafe extern "C" fn(JoystickId) -> *const c_char,
    vendor_for_id: unsafe extern "C" fn(JoystickId) -> u16,
    product_for_id: unsafe extern "C" fn(JoystickId) -> u16,
    type_for_id: unsafe extern "C" fn(JoystickId) -> c_int,
    mapping_for_id: unsafe extern "C" fn(JoystickId) -> *mut c_char,
    open: unsafe extern "C" fn(JoystickId) -> GamepadHandle,
    close: unsafe extern "C" fn(GamepadHandle),
    button: unsafe extern "C" fn(GamepadHandle, c_int) -> bool,
    axis: unsafe extern "C" fn(GamepadHandle, c_int) -> i16,
    rumble: unsafe extern "C" fn(GamepadHandle, u16, u16, u32) -> bool,
    led: unsafe extern "C" fn(GamepadHandle, u8, u8, u8) -> bool,
    player_index: unsafe extern "C" fn(GamepadHandle, c_int) -> bool,
    error: unsafe extern "C" fn() -> *const c_char,
}

/// The SDL entry point `name` in `module`, as the function type `T`.
fn entry<T: Copy>(module: HMODULE, name: &str) -> T {
    let symbol = CString::new(name).expect("a symbol name");
    let address = unsafe { GetProcAddress(module, PCSTR(symbol.as_ptr().cast())) }
        .unwrap_or_else(|| panic!("SDL3 has no {name}"));
    assert_eq!(size_of::<T>(), size_of_val(&address));
    unsafe { std::mem::transmute_copy::<unsafe extern "system" fn() -> isize, T>(&address) }
}

impl Sdl {
    /// Loads SDL3 and starts its gamepad subsystem with background events on, or `None` when
    /// `SDL3_DLL` names no library.
    fn load() -> Option<Self> {
        let path = std::env::var("SDL3_DLL").ok()?;
        let module = unsafe { LoadLibraryW(&HSTRING::from(path.as_str())) }.ok()?;
        let set_hint: unsafe extern "C" fn(*const c_char, *const c_char) -> bool =
            entry(module, "SDL_SetHint");
        let init: unsafe extern "C" fn(u32) -> bool = entry(module, "SDL_Init");
        let sdl = Self {
            _module: module,
            pump_events: entry(module, "SDL_PumpEvents"),
            update_gamepads: entry(module, "SDL_UpdateGamepads"),
            joysticks: entry(module, "SDL_GetJoysticks"),
            free: entry(module, "SDL_free"),
            is_gamepad: entry(module, "SDL_IsGamepad"),
            name_for_id: entry(module, "SDL_GetJoystickNameForID"),
            path_for_id: entry(module, "SDL_GetJoystickPathForID"),
            vendor_for_id: entry(module, "SDL_GetJoystickVendorForID"),
            product_for_id: entry(module, "SDL_GetJoystickProductForID"),
            type_for_id: entry(module, "SDL_GetGamepadTypeForID"),
            mapping_for_id: entry(module, "SDL_GetGamepadMappingForID"),
            open: entry(module, "SDL_OpenGamepad"),
            close: entry(module, "SDL_CloseGamepad"),
            button: entry(module, "SDL_GetGamepadButton"),
            axis: entry(module, "SDL_GetGamepadAxis"),
            rumble: entry(module, "SDL_RumbleGamepad"),
            led: entry(module, "SDL_SetGamepadLED"),
            player_index: entry(module, "SDL_SetGamepadPlayerIndex"),
            error: entry(module, "SDL_GetError"),
        };
        let background = CString::new("SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS").unwrap();
        let on = CString::new("1").unwrap();
        unsafe {
            set_hint(background.as_ptr(), on.as_ptr());
            assert!(init(GAMEPAD_INIT), "SDL_Init: {}", sdl.last_error());
        }
        Some(sdl)
    }

    fn last_error(&self) -> String {
        text(unsafe { (self.error)() })
    }

    fn pump(&self, time: Duration) {
        let until = Instant::now() + time;
        loop {
            unsafe {
                (self.pump_events)();
                (self.update_gamepads)();
            }
            if Instant::now() >= until {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn joystick_ids(&self) -> Vec<JoystickId> {
        let mut count = 0;
        let list = unsafe { (self.joysticks)(&mut count) };
        if list.is_null() {
            return Vec::new();
        }
        let ids = unsafe { std::slice::from_raw_parts(list, count as usize) }.to_vec();
        unsafe { (self.free)(list.cast()) };
        ids
    }

    /// The joysticks that appear within [`APPEAR`] beside the ones in `before`.
    fn new_joysticks(&self, before: &[JoystickId]) -> Vec<JoystickId> {
        let until = Instant::now() + APPEAR;
        while Instant::now() < until {
            self.pump(Duration::from_millis(100));
            let fresh: Vec<_> = self
                .joystick_ids()
                .into_iter()
                .filter(|id| !before.contains(id))
                .collect();
            if !fresh.is_empty() {
                self.pump(SETTLE);
                return self
                    .joystick_ids()
                    .into_iter()
                    .filter(|id| !before.contains(id))
                    .collect();
            }
        }
        Vec::new()
    }

    fn describe(&self, id: JoystickId) -> Seen {
        unsafe {
            Seen {
                id,
                name: text((self.name_for_id)(id)),
                path: text((self.path_for_id)(id)),
                vendor: (self.vendor_for_id)(id),
                product: (self.product_for_id)(id),
                kind: (self.type_for_id)(id),
                gamepad: (self.is_gamepad)(id),
                mapping: {
                    let mapping = (self.mapping_for_id)(id);
                    let owned = text(mapping);
                    if !mapping.is_null() {
                        (self.free)(mapping.cast());
                    }
                    owned
                },
            }
        }
    }
}

fn text(pointer: *const c_char) -> String {
    if pointer.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    }
}

/// What SDL says about one joystick.
#[derive(Debug)]
struct Seen {
    id: JoystickId,
    name: String,
    path: String,
    vendor: u16,
    product: u16,
    kind: c_int,
    gamepad: bool,
    mapping: String,
}

impl Seen {
    fn kind_name(&self) -> &'static str {
        usize::try_from(self.kind)
            .ok()
            .and_then(|kind| TYPE_NAMES.get(kind))
            .copied()
            .unwrap_or("?")
    }
}

/// What one open gamepad reads: the buttons down and every axis.
fn read(sdl: &Sdl, pad: GamepadHandle) -> (Vec<&'static str>, [i16; 6]) {
    let down = (0..BUTTON_NAMES.len())
        .filter(|button| unsafe { (sdl.button)(pad, *button as c_int) })
        .map(|button| BUTTON_NAMES[button])
        .collect();
    let mut axes = [0i16; 6];
    for (axis, value) in axes.iter_mut().enumerate() {
        *value = unsafe { (sdl.axis)(pad, axis as c_int) };
    }
    (down, axes)
}

fn heard(outputs: &Receiver<GamepadOutput>, sdl: &Sdl, time: Duration) -> Vec<GamepadOutput> {
    sdl.pump(time);
    outputs.try_iter().collect()
}

/// What moved between two readings of one gamepad.
fn moved(rest: &(Vec<&'static str>, [i16; 6]), now: &(Vec<&'static str>, [i16; 6])) -> Change {
    let mut change: Change = Vec::new();
    for name in &now.0 {
        if !rest.0.contains(name) {
            change.push((format!("button {name}"), 1));
        }
    }
    for name in &rest.0 {
        if !now.0.contains(name) {
            change.push((format!("button {name}"), -1));
        }
    }
    for (axis, name) in AXIS_NAMES.iter().enumerate() {
        let delta = i32::from(now.1[axis]) - i32::from(rest.1[axis]);
        if delta.abs() > 16384 {
            change.push((format!("axis {name}"), delta.signum() as i8));
        }
    }
    change.sort();
    change
}

/// The SDL button each of the pad's buttons must reach, by place.
fn sdl_button(bit: u16) -> &'static str {
    match bit {
        buttons::A => "south",
        buttons::B => "east",
        buttons::X => "west",
        buttons::Y => "north",
        buttons::BACK => "back",
        buttons::GUIDE => "guide",
        buttons::START => "start",
        buttons::LEFT_THUMB => "left stick",
        buttons::RIGHT_THUMB => "right stick",
        buttons::LEFT_SHOULDER => "left shoulder",
        buttons::RIGHT_SHOULDER => "right shoulder",
        buttons::DPAD_UP => "up",
        buttons::DPAD_DOWN => "down",
        buttons::DPAD_LEFT => "left",
        _ => "right",
    }
}

/// What SDL must see move for one control: its button, its trigger, or its stick's axis, with y
/// growing downward.
fn sdl_wants(control: Control) -> Option<Change> {
    let one = |name: String, way: i8| Some(vec![(name, way)]);
    let stick = |side: &str, x: i16, y: i16| {
        if x != 0 {
            one(format!("axis {side} x"), x.signum() as i8)
        } else {
            one(format!("axis {side} y"), -(y.signum() as i8))
        }
    };
    match control {
        Control::Button(bit) => one(format!("button {}", sdl_button(bit)), 1),
        Control::LeftTrigger => one("axis left trigger".into(), 1),
        Control::RightTrigger => one("axis right trigger".into(), 1),
        Control::LeftStick(x, y) => stick("left", x, y),
        Control::RightStick(x, y) => stick("right", x, y),
    }
}

/// What SDL must make of one profile; to SDL on Windows the generic pad is a plain joystick.
struct Expected {
    kind: &'static str,
    gamepad: bool,
    light_bar: bool,
    player_lamps: bool,
}

fn expected(profile: GamepadProfile) -> Expected {
    let pad = |kind, light_bar, player_lamps| Expected {
        kind,
        gamepad: true,
        light_bar,
        player_lamps,
    };
    match profile {
        GamepadProfile::Xbox360 => pad("xbox 360", false, false),
        GamepadProfile::XboxOne | GamepadProfile::XboxSeries => pad("xbox one", false, false),
        GamepadProfile::DualShock4 => pad("ps4", true, false),
        GamepadProfile::DualSense => pad("ps5", true, true),
        GamepadProfile::SwitchPro => pad("switch pro", false, true),
        _ => Expected {
            kind: "standard",
            gamepad: false,
            light_bar: false,
            player_lamps: false,
        },
    }
}

#[test]
#[ignore = "requires the AllunoVHID bus and SDL3_DLL"]
fn every_pad_profile_reaches_sdl_as_its_controller() {
    let Some(sdl) = Sdl::load() else {
        eprintln!("SDL3_DLL names no SDL3 library, skipping");
        return;
    };
    sdl.pump(Duration::from_secs(1));
    let input = Input::open(Options::default()).expect("the host opens");
    let mut wrong = Vec::new();
    for profile in GamepadProfile::ALL.iter().copied() {
        let wanted = expected(profile);
        let before = sdl.joystick_ids();
        let mut pad = input.gamepad(profile).expect("the profile plugs");
        let (tx, outputs) = channel();
        pad.on_output(Box::new(move |output| {
            let _ = tx.send(output);
        }))
        .expect("the pad takes an output sink");
        pad.submit(&GamepadState::default())
            .expect("a neutral report");
        let fresh = sdl.new_joysticks(&before);
        let Some(seen) = fresh.first().map(|id| sdl.describe(*id)) else {
            wrong.push(format!("{profile:?}: SDL saw no joystick"));
            continue;
        };
        println!(
            "{profile:?}: {:?} {:04X}:{:04X} type {} gamepad {} at {}",
            seen.name,
            seen.vendor,
            seen.product,
            seen.kind_name(),
            seen.gamepad,
            seen.path
        );
        println!("   mapping {}", seen.mapping);
        if seen.kind_name() != wanted.kind || seen.gamepad != wanted.gamepad {
            wrong.push(format!(
                "{profile:?}: SDL took it for {} (gamepad {}), not {}",
                seen.kind_name(),
                seen.gamepad,
                wanted.kind
            ));
        }
        if !seen.gamepad {
            drop(pad);
            sdl.pump(Duration::from_secs(1));
            continue;
        }
        let handle = unsafe { (sdl.open)(seen.id) };
        assert!(!handle.is_null(), "SDL_OpenGamepad: {}", sdl.last_error());
        sdl.pump(SETTLE);
        let _ = outputs.try_iter().count();
        let rest = read(&sdl, handle);
        if !rest.0.is_empty() || rest.1.iter().any(|axis| axis.unsigned_abs() > 1024) {
            wrong.push(format!("{profile:?}: at rest {rest:?}"));
        }
        let (_, lines) = sweep(
            &controls::controls(),
            |state| pad.submit(state).expect("a report"),
            || {
                sdl.pump(Duration::from_millis(20));
                moved(&rest, &read(&sdl, handle))
            },
            sdl_wants,
        );
        wrong.extend(lines.into_iter().map(|line| format!("{profile:?}: {line}")));
        let _ = outputs.try_iter().count();
        unsafe { (sdl.rumble)(handle, 0xFFFF, 0x8000, 1000) };
        let rumble = heard(&outputs, &sdl, SETTLE);
        if !rumble.iter().any(|output| {
            matches!(output, GamepadOutput::Rumble { large: 255, small } if (127..=128).contains(small))
        }) {
            wrong.push(format!("{profile:?}: SDL's rumble arrived as {rumble:?}"));
        }
        if wanted.light_bar {
            unsafe { (sdl.led)(handle, 255, 0, 128) };
            let lit = heard(&outputs, &sdl, SETTLE);
            if !lit.contains(&GamepadOutput::Rgb {
                r: 255,
                g: 0,
                b: 128,
            }) {
                wrong.push(format!("{profile:?}: SDL's light bar arrived as {lit:?}"));
            }
        }
        if wanted.player_lamps {
            unsafe { (sdl.player_index)(handle, 1) };
            let lamps = heard(&outputs, &sdl, SETTLE);
            if !lamps.contains(&GamepadOutput::PlayerLed(2)) {
                wrong.push(format!("{profile:?}: SDL's player 2 arrived as {lamps:?}"));
            }
        }
        unsafe { (sdl.close)(handle) };
        drop(pad);
        sdl.pump(Duration::from_secs(1));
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
