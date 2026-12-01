//! The wlroots input path (Sway, Hyprland and the other wlroots desktops): a virtual pointer
//! placed across the whole output layout, and a virtual keyboard given the seat's own keymap so
//! the session's layout applies, with the modifier state tracked here as the protocol asks.

use std::ffi::CString;
use std::marker::PhantomData;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

use alluno_input_core::{Error, Key, Keyboard, Mouse, MouseButton, Result};
use wayland_client::protocol::wl_pointer;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1 as keyboard_manager,
    zwp_virtual_keyboard_v1 as virtual_keyboard,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1 as pointer_manager, zwlr_virtual_pointer_v1 as virtual_pointer,
};

use crate::devices::button_code;
use crate::keymap;
use crate::wayland::{SeatKeymap, Session, axis_point};
use crate::xkb::Xkb;

const POINTER: &str = "zwlr_virtual_pointer_manager_v1";
const KEYBOARD: &str = "zwp_virtual_keyboard_manager_v1";
/// `wl_keyboard.keymap_format.xkb_v1`.
const XKB_V1: u32 = 1;

/// Whether the compositor offers a virtual pointer.
pub(crate) fn offers_pointer(session: &Session) -> bool {
    session.offers(POINTER, 1)
}

/// Whether the compositor offers a virtual keyboard.
pub(crate) fn offers_keyboard(session: &Session) -> bool {
    session.offers(KEYBOARD, 1)
}

/// Milliseconds on the monotonic clock, the event time the protocols take.
fn now_ms() -> u32 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid timespec for the call to fill.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    (now.tv_sec as u64 * 1000 + now.tv_nsec as u64 / 1_000_000) as u32
}

/// A pointer the compositor places across its whole output layout.
pub struct WlrMouse {
    session: Session,
    pointer: virtual_pointer::ZwlrVirtualPointerV1,
    _thread: PhantomData<*const ()>,
}

impl WlrMouse {
    /// Asks the compositor for a virtual pointer on its seat.
    pub fn open() -> Result<Self> {
        let session = Session::open()?;
        if !offers_pointer(&session) {
            return Err(Error::unavailable(
                "the compositor offers no virtual pointer",
            ));
        }
        let qh = session.queue.handle();
        let manager: pointer_manager::ZwlrVirtualPointerManagerV1 = session
            .globals
            .bind(&qh, 1..=2, ())
            .map_err(Error::backend)?;
        let seat = session.seat();
        let pointer = manager.create_virtual_pointer(seat.as_ref(), &qh, ());
        session.flush()?;
        Ok(Self {
            session,
            pointer,
            _thread: PhantomData,
        })
    }

    fn wheel_axis(&self, axis: wl_pointer::Axis, notches: i32, vertical: bool) {
        let value = crate::kwin::wheel_value(notches, vertical);
        let discrete = if vertical { -notches } else { notches };
        self.pointer.axis_discrete(now_ms(), axis, value, discrete);
    }
}

impl Mouse for WlrMouse {
    fn move_abs(&mut self, x: u16, y: u16) -> Result<()> {
        self.session.refresh();
        let extent = self
            .session
            .extent()
            .ok_or_else(|| Error::unavailable("the compositor lists no outputs"))?;
        self.pointer.motion_absolute(
            now_ms(),
            axis_point(x, 0, extent.width) as u32,
            axis_point(y, 0, extent.height) as u32,
            extent.width as u32,
            extent.height as u32,
        );
        self.pointer.frame();
        self.session.flush()
    }

    fn move_rel(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.pointer.motion(now_ms(), f64::from(dx), f64::from(dy));
        self.pointer.frame();
        self.session.flush()
    }

    fn button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
        let code = button_code(button).ok_or(Error::Unsupported)?;
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        self.pointer.button(now_ms(), u32::from(code), state);
        self.pointer.frame();
        self.session.flush()
    }

    fn wheel(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
        if dy != 0 {
            self.wheel_axis(wl_pointer::Axis::VerticalScroll, dy, true);
        }
        if dx != 0 {
            self.wheel_axis(wl_pointer::Axis::HorizontalScroll, dx, false);
        }
        self.pointer.frame();
        self.session.flush()
    }
}

/// The keymap text in a keymap file the compositor handed over.
fn read_keymap(keymap: &SeatKeymap) -> Result<String> {
    let size = keymap.size as usize;
    // SAFETY: a private read-only mapping of the compositor's keymap file, unmapped below.
    let memory = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            keymap.fd.as_raw_fd(),
            0,
        )
    };
    if memory == libc::MAP_FAILED {
        return Err(Error::backend("could not map the seat's keymap"));
    }
    // SAFETY: the mapping spans `size` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(memory.cast::<u8>(), size) };
    let text =
        String::from_utf8_lossy(bytes.split(|b| *b == 0).next().unwrap_or(bytes)).into_owned();
    // SAFETY: unmapping the region mapped above, once.
    unsafe { libc::munmap(memory, size) };
    Ok(text)
}

/// A keymap file holding `text`, NUL-terminated as the protocol asks.
fn keymap_file(text: &str) -> Result<(OwnedFd, u32)> {
    let text = CString::new(text).map_err(Error::backend)?;
    let bytes = text.as_bytes_with_nul();
    // SAFETY: memfd_create with a NUL-terminated name; the result is checked.
    let raw = unsafe { libc::memfd_create(c"alluno-keymap".as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(Error::backend("memfd_create failed"));
    }
    // SAFETY: a new descriptor this process owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut written = 0;
    while written < bytes.len() {
        // SAFETY: writing from the keymap bytes still to go.
        let n = unsafe {
            libc::write(
                fd.as_raw_fd(),
                bytes[written..].as_ptr().cast(),
                bytes.len() - written,
            )
        };
        if n <= 0 {
            return Err(Error::backend("could not write the keymap"));
        }
        written += n as usize;
    }
    Ok((fd, bytes.len() as u32))
}

/// A keyboard on the compositor's seat that types with the seat's keymap.
pub struct WlrKeyboard {
    session: Session,
    keyboard: virtual_keyboard::ZwpVirtualKeyboardV1,
    xkb: Xkb,
    _thread: PhantomData<*const ()>,
}

impl WlrKeyboard {
    /// Asks the compositor for a virtual keyboard and gives it the seat's keymap, or xkb's
    /// default one when the seat has no keyboard yet.
    pub fn open() -> Result<Self> {
        let mut session = Session::open()?;
        if !offers_keyboard(&session) {
            return Err(Error::unavailable(
                "the compositor offers no virtual keyboard",
            ));
        }
        let seat = session
            .seat()
            .ok_or_else(|| Error::unavailable("the compositor has no seat"))?;
        let _ = session.watch_keymap(&seat);
        let (xkb, fd, size) = match session.state.keymap.take() {
            Some(keymap) if keymap.format == XKB_V1 => {
                let xkb = Xkb::from_text(&read_keymap(&keymap)?)?;
                (xkb, keymap.fd, keymap.size)
            }
            _ => {
                let (xkb, text) = Xkb::default_keymap()?;
                let (fd, size) = keymap_file(&text)?;
                (xkb, fd, size)
            }
        };
        let qh = session.queue.handle();
        let manager: keyboard_manager::ZwpVirtualKeyboardManagerV1 = session
            .globals
            .bind(&qh, 1..=1, ())
            .map_err(Error::backend)?;
        let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
        keyboard.keymap(XKB_V1, fd.as_fd(), size);
        session.flush()?;
        Ok(Self {
            session,
            keyboard,
            xkb,
            _thread: PhantomData,
        })
    }
}

impl Keyboard for WlrKeyboard {
    fn key(&mut self, key: Key, pressed: bool) -> Result<()> {
        let code = keymap::to_evdev(key);
        self.keyboard
            .key(now_ms(), u32::from(code), u32::from(pressed));
        if let Some(mods) = self.xkb.update(code, pressed) {
            self.keyboard
                .modifiers(mods.depressed, mods.latched, mods.locked, mods.group);
        }
        self.session.flush()
    }
}
