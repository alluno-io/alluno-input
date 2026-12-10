//! A gamepad on `uhid`, speaking one profile's HID protocol through the
//! shared codec: the kernel binds `hid-playstation`, `hid-nintendo` or the
//! generic HID driver to the node and every consumer above sees the real pad.

use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alluno_input_core::hid::PadCodec;
use alluno_input_core::{
    Error, Gamepad, GamepadOutput, GamepadProfile, GamepadState, OutputSink, Result,
};

use crate::uhid::{
    BUS_BLUETOOTH, BUS_USB, Device, Request, UHID_FEATURE_REPORT, UHID_OPEN, UHID_START,
};

/// How long the pad repeats its latest reports once the kernel starts or opens the node, and how
/// often: a driver drops the reports that come before it has bound, and the kernel would hold its
/// zeros, sticks pushed all the way, until the pad next changed.
const REPEAT_FOR: Duration = Duration::from_secs(3);
const REPEAT_EVERY_MS: i32 = 100;

/// The reports that carry the pad's current state.
struct Latest {
    report: Vec<u8>,
    follow_up: Option<Vec<u8>>,
}

/// A pad on uhid.
pub struct UhidGamepad {
    device: Device,
    codec: Arc<Mutex<PadCodec>>,
    latest: Arc<Mutex<Latest>>,
    stop: Arc<AtomicBool>,
    _thread: PhantomData<*const ()>,
}

impl UhidGamepad {
    /// Creates the node for a profile; a profile without a HID codec is unsupported.
    pub fn create(name: &str, profile: GamepadProfile) -> Result<Self> {
        let mut codec = PadCodec::new(profile).ok_or(Error::Unsupported)?;
        let bus = if codec.bluetooth() {
            BUS_BLUETOOTH
        } else {
            BUS_USB
        };
        let device = Device::create(name, bus, codec.identity(), codec.linux_descriptor())?;
        let latest = Latest {
            report: codec.encode(&GamepadState::default()),
            follow_up: None,
        };
        Ok(Self {
            device,
            codec: Arc::new(Mutex::new(codec)),
            latest: Arc::new(Mutex::new(latest)),
            stop: Arc::new(AtomicBool::new(false)),
            _thread: PhantomData,
        })
    }
}

impl Gamepad for UhidGamepad {
    fn submit(&mut self, state: &GamepadState) -> Result<()> {
        let mut latest = self.latest.lock().unwrap();
        let (report, follow_up) = {
            let mut codec = self.codec.lock().unwrap();
            (codec.encode(state), codec.follow_up(state))
        };
        self.device.input(&report)?;
        if let Some(extra) = &follow_up {
            self.device.input(extra)?;
        }
        latest.report = report;
        if follow_up.is_some() {
            latest.follow_up = follow_up;
        }
        Ok(())
    }

    fn on_output(&mut self, mut sink: OutputSink) -> Result<()> {
        let mut reader = self.device.reader()?;
        let codec = self.codec.clone();
        let latest = self.latest.clone();
        let stop = self.stop.clone();
        std::thread::Builder::new()
            .name("uhid-output".into())
            .spawn(move || {
                let mut repeat_until = None;
                let repeating =
                    |until: Option<Instant>| until.is_some_and(|until| Instant::now() < until);
                while !stop.load(Ordering::Relaxed) {
                    let wait = if repeating(repeat_until) {
                        REPEAT_EVERY_MS
                    } else {
                        500
                    };
                    let request = match reader.next(wait) {
                        Ok(request) => request,
                        Err(_) => break,
                    };
                    match request {
                        Some(Request::Output(report)) => {
                            let decoded = codec.lock().unwrap().decode(&report);
                            for output in decoded.outputs {
                                sink(output);
                            }
                            if let Some(reply) = decoded.reply {
                                let _ = reader.input(&reply);
                            }
                        }
                        Some(Request::SetReport { id, report }) => {
                            sink(GamepadOutput::Raw(report));
                            let _ = reader.reply_set(id, true);
                        }
                        Some(Request::GetReport { id, number, kind }) => {
                            let answer = if kind == UHID_FEATURE_REPORT {
                                codec
                                    .lock()
                                    .unwrap()
                                    .features()
                                    .iter()
                                    .find(|feature| feature.id == number)
                                    .map(|feature| feature.data.to_vec())
                            } else {
                                None
                            };
                            let _ = reader.reply_get(id, answer.as_deref());
                        }
                        Some(Request::Other(kind)) if kind == UHID_START || kind == UHID_OPEN => {
                            repeat_until = Some(Instant::now() + REPEAT_FOR);
                        }
                        Some(Request::Other(_)) | None => {}
                    }
                    if repeating(repeat_until) {
                        let latest = latest.lock().unwrap();
                        let _ = reader.input(&latest.report);
                        if let Some(extra) = &latest.follow_up {
                            let _ = reader.input(extra);
                        }
                    }
                }
            })
            .map_err(Error::Io)?;
        Ok(())
    }

    fn slot(&mut self) -> Option<u8> {
        None
    }
}

impl Drop for UhidGamepad {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
