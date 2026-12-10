//! Guards every pad profile at the kernel, where games without SDL, Wine and browsers read
//! controllers: each pad the host plugs must come up under the driver Linux gives the real
//! controller, every button, trigger and stick direction, pressed alone, must move its own key or
//! axis on the pad's input device and let go of it again, and rumble played through the device's
//! force feedback must reach the host. The pads on uhid need write access to /dev/uhid.
//! Run: cargo test -p alluno-input-linux --test hw_evdev -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "linux")]

mod controls;

use std::collections::BTreeSet;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use alluno_input_core::{GamepadOutput, GamepadProfile, GamepadState, Host, Options, buttons};
use alluno_input_linux::Input;
use controls::{Change, Control, sweep};

const APPEAR: Duration = Duration::from_secs(10);
const SETTLE: Duration = Duration::from_millis(800);

const EV_FF: u16 = 0x15;
const FF_RUMBLE: u16 = 0x50;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05;
const ABS_MAX: u16 = 0x3f;
const KEY_MAX: usize = 0x2ff;

const fn ioc(dir: u64, nr: u64, size: u64) -> libc::c_ulong {
    ((dir << 30) | (size << 16) | ((b'E' as u64) << 8) | nr) as libc::c_ulong
}

const EVIOCGKEY: libc::c_ulong = ioc(2, 0x18, (KEY_MAX / 8 + 1) as u64);
const EVIOCSFF: libc::c_ulong = ioc(1, 0x80, 48);
const EVIOCRMFF: libc::c_ulong = ioc(1, 0x81, 4);

fn inputs() -> BTreeSet<String> {
    std::fs::read_dir("/sys/class/input")
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("input"))
                .collect()
        })
        .unwrap_or_default()
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path)
        .map(|text| text.trim().to_string())
        .unwrap_or_default()
}

/// Whether bit `bit` is set in a sysfs capability mask, words written most significant first.
fn has_bit(mask: &str, bit: usize) -> bool {
    let words: Vec<u64> = mask
        .split_whitespace()
        .rev()
        .map(|word| u64::from_str_radix(word, 16).unwrap_or(0))
        .collect();
    words
        .get(bit / 64)
        .is_some_and(|word| word & (1 << (bit % 64)) != 0)
}

/// One input device the kernel made for a pad.
#[derive(Debug)]
struct Node {
    input: String,
    name: String,
    event: Option<String>,
    driver: String,
    keys: bool,
    axes: Vec<u16>,
    rumble: bool,
    leds: Vec<String>,
}

/// The HID device a uhid node hangs from, or `None` for a uinput device.
fn hid_device(input: &str) -> Option<PathBuf> {
    let device = std::fs::canonicalize(format!("/sys/class/input/{input}/device")).ok()?;
    device
        .ancestors()
        .find(|path| path.join("driver").exists() && path.to_string_lossy().contains("/uhid/"))
        .map(Path::to_path_buf)
}

fn node(input: &str) -> Node {
    let base = PathBuf::from("/sys/class/input").join(input);
    let event = std::fs::read_dir(&base).ok().and_then(|entries| {
        entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .find(|name| name.starts_with("event"))
    });
    let hid = hid_device(input);
    let driver = hid
        .as_ref()
        .and_then(|path| std::fs::read_link(path.join("driver")).ok())
        .and_then(|link| {
            link.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "uinput".into());
    let leds = hid
        .as_ref()
        .and_then(|path| std::fs::read_dir(path.join("leds")).ok())
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    let key_mask = read(base.join("capabilities/key"));
    let abs_mask = read(base.join("capabilities/abs"));
    Node {
        input: input.to_string(),
        name: read(base.join("name")),
        event,
        driver,
        keys: has_bit(&key_mask, 0x130) || has_bit(&key_mask, 0x120),
        axes: (0..=ABS_MAX)
            .filter(|axis| has_bit(&abs_mask, usize::from(*axis)))
            .collect(),
        rumble: has_bit(&read(base.join("capabilities/ff")), FF_RUMBLE as usize),
        leds,
    }
}

/// The input devices that appear within [`APPEAR`] beside `before`, once they have settled.
fn new_nodes(before: &BTreeSet<String>) -> Vec<Node> {
    let until = Instant::now() + APPEAR;
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
        if inputs().difference(before).next().is_some() {
            std::thread::sleep(SETTLE);
            return inputs()
                .difference(before)
                .map(|input| node(input))
                .collect();
        }
    }
    Vec::new()
}

/// The keys down and where each axis sits, -1.0 at its minimum and 1.0 at its maximum.
type Snapshot = (BTreeSet<u16>, Vec<(u16, f64)>);

/// An open event device.
struct Event(libc::c_int);

impl Event {
    fn open(name: &str) -> Option<Self> {
        let path = CString::new(format!("/dev/input/{name}")).ok()?;
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
        (fd >= 0).then_some(Self(fd))
    }

    fn axis(&self, axis: u16) -> f64 {
        let mut info = [0i32; 6];
        let request = ioc(2, 0x40 + u64::from(axis), 24);
        if unsafe { libc::ioctl(self.0, request, info.as_mut_ptr()) } < 0 {
            return f64::NAN;
        }
        let (value, minimum, maximum) = (info[0], info[1], info[2]);
        2.0 * f64::from(value - minimum) / f64::from((maximum - minimum).max(1)) - 1.0
    }

    fn snapshot(&self, axes: &[u16]) -> Snapshot {
        let mut bits = [0u8; KEY_MAX / 8 + 1];
        unsafe { libc::ioctl(self.0, EVIOCGKEY, bits.as_mut_ptr()) };
        let keys = (0..=KEY_MAX)
            .filter(|code| bits[code / 8] & (1 << (code % 8)) != 0)
            .map(|code| code as u16)
            .collect();
        (
            keys,
            axes.iter().map(|axis| (*axis, self.axis(*axis))).collect(),
        )
    }

    /// Plays a full-strength strong motor and a half-strength weak one for a second.
    fn rumble(&self) -> bool {
        let mut effect = [0u8; 48];
        effect[0..2].copy_from_slice(&FF_RUMBLE.to_ne_bytes());
        effect[2..4].copy_from_slice(&(-1i16).to_ne_bytes());
        effect[10..12].copy_from_slice(&1000u16.to_ne_bytes());
        effect[16..18].copy_from_slice(&0xFFFFu16.to_ne_bytes());
        effect[18..20].copy_from_slice(&0x8000u16.to_ne_bytes());
        if unsafe { libc::ioctl(self.0, EVIOCSFF, effect.as_mut_ptr()) } < 0 {
            return false;
        }
        let id = i16::from_ne_bytes([effect[2], effect[3]]);
        let mut play = [0u8; 24];
        play[16..18].copy_from_slice(&EV_FF.to_ne_bytes());
        play[18..20].copy_from_slice(&(id as u16).to_ne_bytes());
        play[20..24].copy_from_slice(&1i32.to_ne_bytes());
        let written = unsafe { libc::write(self.0, play.as_ptr().cast(), play.len()) };
        std::thread::sleep(SETTLE);
        unsafe { libc::ioctl(self.0, EVIOCRMFF, libc::c_int::from(id)) };
        written == play.len() as isize
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

/// What moved between two snapshots of one device: keys pressed or let go, and axes that crossed
/// a quarter of their range.
fn moved(rest: &Snapshot, now: &Snapshot) -> Change {
    let mut change: Change = Vec::new();
    for code in now.0.difference(&rest.0) {
        change.push((format!("key {code:#05x}"), 1));
    }
    for code in rest.0.difference(&now.0) {
        change.push((format!("key {code:#05x}"), -1));
    }
    for ((axis, before), (_, after)) in rest.1.iter().zip(&now.1) {
        let delta = after - before;
        if delta.abs() > 0.5 {
            change.push((format!("abs {axis:#04x}"), delta.signum() as i8));
        }
    }
    change.sort();
    change
}

/// The codes the kernel's own Xbox 360 driver gives each control, `BTN_X` and `BTN_Y` included;
/// the generic pad's Linux layout lands on the same ones, and SDL, Steam and Linux games read both
/// through them.
fn xpad(control: Control) -> Change {
    let key = |code: u16| vec![(format!("key {code:#05x}"), 1)];
    let abs = |axis: u16, way: i8| vec![(format!("abs {axis:#04x}"), way)];
    let stick = |x_axis: u16, y_axis: u16, x: i16, y: i16| {
        if x != 0 {
            abs(x_axis, x.signum() as i8)
        } else {
            abs(y_axis, -(y.signum() as i8))
        }
    };
    match control {
        Control::Button(bit) => match bit {
            buttons::A => key(0x130),
            buttons::B => key(0x131),
            buttons::X => key(0x133),
            buttons::Y => key(0x134),
            buttons::LEFT_SHOULDER => key(0x136),
            buttons::RIGHT_SHOULDER => key(0x137),
            buttons::BACK => key(0x13a),
            buttons::START => key(0x13b),
            buttons::GUIDE => key(0x13c),
            buttons::LEFT_THUMB => key(0x13d),
            buttons::RIGHT_THUMB => key(0x13e),
            buttons::DPAD_UP => abs(0x11, -1),
            buttons::DPAD_DOWN => abs(0x11, 1),
            buttons::DPAD_LEFT => abs(0x10, -1),
            _ => abs(0x10, 1),
        },
        Control::LeftTrigger => abs(ABS_Z, 1),
        Control::RightTrigger => abs(ABS_RZ, 1),
        Control::LeftStick(x, y) => stick(ABS_X, ABS_Y, x, y),
        Control::RightStick(x, y) => stick(ABS_RX, ABS_RY, x, y),
    }
}

/// The driver Linux gives the real controller, and whether that driver offers rumble and the
/// player lights.
fn expected(profile: GamepadProfile) -> (&'static str, bool, bool) {
    match profile {
        GamepadProfile::Xbox360 | GamepadProfile::DualShock4 => ("uinput", true, false),
        GamepadProfile::XboxOne | GamepadProfile::XboxSeries => ("microsoft", true, false),
        GamepadProfile::DualSense => ("playstation", true, true),
        GamepadProfile::SwitchPro => ("nintendo", true, true),
        _ => ("hid-generic", false, false),
    }
}

/// The axes a profile's sticks sit on at the kernel, `None` for the pads on uinput.
fn sticks(profile: GamepadProfile) -> Option<[u16; 4]> {
    match profile {
        GamepadProfile::XboxOne | GamepadProfile::XboxSeries => Some([ABS_X, ABS_Y, ABS_Z, ABS_RZ]),
        GamepadProfile::DualSense | GamepadProfile::SwitchPro | GamepadProfile::GenericHid => {
            Some([ABS_X, ABS_Y, ABS_RX, ABS_RY])
        }
        _ => None,
    }
}

/// The gamepad input device among a pad's nodes.
fn gamepad_node(nodes: &[Node]) -> Option<&Node> {
    nodes
        .iter()
        .find(|node| node.keys && node.axes.contains(&ABS_X))
}

#[test]
#[ignore = "requires /dev/uinput and /dev/uhid"]
fn every_pad_profile_reaches_the_kernel_as_its_controller() {
    let input = Input::open(Options::default()).expect("the host opens");
    let mut wrong = Vec::new();
    for profile in GamepadProfile::ALL.iter().copied() {
        let (driver, rumbles, lamps) = expected(profile);
        let before = inputs();
        let mut pad = match input.gamepad(profile) {
            Ok(pad) => pad,
            Err(error) => {
                wrong.push(format!("{profile:?}: does not plug: {error}"));
                continue;
            }
        };
        let (tx, outputs) = channel();
        pad.on_output(Box::new(move |output| {
            let _ = tx.send(output);
        }))
        .expect("the pad takes an output sink");
        pad.submit(&GamepadState::default())
            .expect("a neutral report");
        let nodes = new_nodes(&before);
        for node in &nodes {
            println!(
                "{profile:?}: {} {:?} {} driver {} keys {} axes {:?} rumble {} leds {:?}",
                node.input,
                node.name,
                node.event.as_deref().unwrap_or("-"),
                node.driver,
                node.keys,
                node.axes,
                node.rumble,
                node.leds
            );
        }
        let Some(main) = gamepad_node(&nodes) else {
            wrong.push(format!(
                "{profile:?}: no gamepad input device among {nodes:?}"
            ));
            continue;
        };
        if main.driver != driver {
            wrong.push(format!(
                "{profile:?}: bound by {}, not {driver}",
                main.driver
            ));
        }
        if main.rumble != rumbles {
            wrong.push(format!(
                "{profile:?}: force feedback {}, not {rumbles}",
                main.rumble
            ));
        }
        let player_lamps = main.leds.iter().any(|led| led.contains("player"));
        if lamps && !player_lamps {
            wrong.push(format!(
                "{profile:?}: no player lights among {:?}",
                main.leds
            ));
        }
        let Some(device) = main.event.as_deref().and_then(Event::open) else {
            wrong.push(format!("{profile:?}: {:?} does not open", main.event));
            continue;
        };
        std::thread::sleep(SETTLE);
        let rest = device.snapshot(&main.axes);
        if !rest.0.is_empty() {
            wrong.push(format!("{profile:?}: keys {:?} down at rest", rest.0));
        }
        let (seen, lines) = sweep(
            &controls::controls(),
            |state| pad.submit(state).expect("a report"),
            || moved(&rest, &device.snapshot(&main.axes)),
            |control| {
                matches!(
                    profile,
                    GamepadProfile::Xbox360 | GamepadProfile::GenericHid
                )
                .then(|| xpad(control))
            },
        );
        println!(
            "   {}",
            seen.iter()
                .map(|(control, change)| format!("{} {change:?}", control.name()))
                .collect::<Vec<_>>()
                .join(" | ")
        );
        wrong.extend(lines.into_iter().map(|line| format!("{profile:?}: {line}")));
        if main.rumble {
            let _ = outputs.try_iter().count();
            let played = device.rumble();
            let heard: Vec<_> = outputs.try_iter().collect();
            println!("   rumble played {played}: {heard:?}");
            if !heard.iter().any(
                |output| matches!(output, GamepadOutput::Rumble { large, small } if *large >= 200 && (96..=160).contains(small)),
            ) {
                wrong.push(format!(
                    "{profile:?}: the kernel's rumble arrived as {heard:?}"
                ));
            }
        }
        drop(device);
        drop(pad);
        std::thread::sleep(Duration::from_secs(1));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
#[ignore = "requires /dev/uhid"]
fn regression_a_pad_on_uhid_rests_centered_before_anything_moves() {
    let input = Input::open(Options::default()).expect("the host opens");
    let mut wrong = Vec::new();
    for profile in GamepadProfile::ALL.iter().copied() {
        let Some(axes) = sticks(profile) else {
            continue;
        };
        let before = inputs();
        let mut pad = input.gamepad(profile).expect("the profile plugs");
        pad.on_output(Box::new(|_| {}))
            .expect("the pad takes an output sink");
        pad.submit(&GamepadState::default())
            .expect("a neutral report");
        let nodes = new_nodes(&before);
        let Some(device) = gamepad_node(&nodes)
            .and_then(|node| node.event.as_deref())
            .and_then(Event::open)
        else {
            wrong.push(format!("{profile:?}: no gamepad input device opens"));
            continue;
        };
        let centered = |device: &Event| axes.iter().all(|axis| device.axis(*axis).abs() < 0.15);
        let until = Instant::now() + Duration::from_secs(3);
        while !centered(&device) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        let settled = axes.map(|axis| device.axis(axis));
        println!("{profile:?}: sticks at rest {settled:.2?}");
        if !centered(&device) {
            wrong.push(format!("{profile:?}: sticks rest at {settled:.2?}"));
        }
        drop(device);
        drop(pad);
        std::thread::sleep(Duration::from_secs(1));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
