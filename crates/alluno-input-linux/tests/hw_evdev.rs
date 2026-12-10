//! Guards every pad profile at the kernel, where games without SDL, Wine and browsers read
//! controllers: a pad on uhid must rest centered before anything moves. The pads on uhid need
//! write access to /dev/uhid.
//! Run: cargo test -p alluno-input-linux --test hw_evdev -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "linux")]

use std::collections::BTreeSet;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use alluno_input_core::{GamepadProfile, GamepadState, Host, Options};
use alluno_input_linux::Input;

const APPEAR: Duration = Duration::from_secs(10);
const SETTLE: Duration = Duration::from_millis(800);

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05;
const ABS_MAX: u16 = 0x3f;

const fn ioc(dir: u64, nr: u64, size: u64) -> libc::c_ulong {
    ((dir << 30) | (size << 16) | ((b'E' as u64) << 8) | nr) as libc::c_ulong
}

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
    event: Option<String>,
    keys: bool,
    axes: Vec<u16>,
}

fn node(input: &str) -> Node {
    let base = PathBuf::from("/sys/class/input").join(input);
    let event = std::fs::read_dir(&base).ok().and_then(|entries| {
        entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .find(|name| name.starts_with("event"))
    });
    let key_mask = read(base.join("capabilities/key"));
    let abs_mask = read(base.join("capabilities/abs"));
    Node {
        event,
        keys: has_bit(&key_mask, 0x130) || has_bit(&key_mask, 0x120),
        axes: (0..=ABS_MAX)
            .filter(|axis| has_bit(&abs_mask, usize::from(*axis)))
            .collect(),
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
}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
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
