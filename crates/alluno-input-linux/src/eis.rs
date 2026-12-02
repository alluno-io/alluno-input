//! Emulated input over an EIS socket (libei, loaded at run time), the path GNOME's Mutter and
//! the desktop portal hand out: the compositor makes the devices, positions are logical
//! coordinates across the regions it lists, and keys go through its own keymap.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::marker::PhantomData;
use std::os::fd::{IntoRawFd, OwnedFd};
use std::time::{Duration, Instant};

use alluno_input_core::{Error, Key, Keyboard, Mouse, MouseButton, Result};

use crate::devices::button_code;
use crate::keymap;
use crate::wayland::{Rect, axis_point, union};

const LIBRARY: &CStr = c"libei.so.1";
/// How long the compositor may take to hand over a device.
const SETUP_TIMEOUT: Duration = Duration::from_secs(3);
/// One wheel notch in the discrete scroll's units.
pub const NOTCH: i32 = 120;

const CAP_POINTER: c_int = 1 << 0;
const CAP_POINTER_ABSOLUTE: c_int = 1 << 1;
const CAP_KEYBOARD: c_int = 1 << 2;
const CAP_SCROLL: c_int = 1 << 4;
const CAP_BUTTON: c_int = 1 << 5;

const EVENT_DISCONNECT: c_int = 2;
const EVENT_SEAT_ADDED: c_int = 3;
const EVENT_DEVICE_ADDED: c_int = 5;
const EVENT_DEVICE_REMOVED: c_int = 6;
const EVENT_DEVICE_PAUSED: c_int = 7;
const EVENT_DEVICE_RESUMED: c_int = 8;

/// The capabilities in the mask `want` one by one, as the seat binds them: each its own
/// argument, the list ending at the first zero.
pub fn capability_list(want: c_int) -> [c_int; 7] {
    let mut list = [0; 7];
    for (slot, bit) in list
        .iter_mut()
        .zip((0..7).map(|bit| 1 << bit).filter(|bit| want & bit != 0))
    {
        *slot = bit;
    }
    list
}

/// The discrete scroll EIS takes for `notches` on one axis, where positive notches are right
/// and up and a positive value scrolls right and down.
pub fn scroll_value(notches: i32, vertical: bool) -> i32 {
    let value = notches.saturating_mul(NOTCH);
    if vertical { -value } else { value }
}

type Ptr = *mut c_void;

/// The libei calls this client makes, looked up once.
struct Api {
    library: Ptr,
    new_sender: unsafe extern "C" fn(Ptr) -> Ptr,
    configure_name: unsafe extern "C" fn(Ptr, *const c_char),
    setup_backend_fd: unsafe extern "C" fn(Ptr, c_int) -> c_int,
    get_fd: unsafe extern "C" fn(Ptr) -> c_int,
    dispatch: unsafe extern "C" fn(Ptr),
    get_event: unsafe extern "C" fn(Ptr) -> Ptr,
    event_get_type: unsafe extern "C" fn(Ptr) -> c_int,
    event_get_seat: unsafe extern "C" fn(Ptr) -> Ptr,
    event_get_device: unsafe extern "C" fn(Ptr) -> Ptr,
    event_unref: unsafe extern "C" fn(Ptr) -> Ptr,
    seat_bind_capabilities: unsafe extern "C" fn(Ptr, ...),
    device_ref: unsafe extern "C" fn(Ptr) -> Ptr,
    device_unref: unsafe extern "C" fn(Ptr) -> Ptr,
    device_has_capability: unsafe extern "C" fn(Ptr, c_int) -> bool,
    device_start_emulating: unsafe extern "C" fn(Ptr, u32),
    device_frame: unsafe extern "C" fn(Ptr, u64),
    now: unsafe extern "C" fn(Ptr) -> u64,
    pointer_motion: unsafe extern "C" fn(Ptr, f64, f64),
    pointer_motion_absolute: unsafe extern "C" fn(Ptr, f64, f64),
    button_button: unsafe extern "C" fn(Ptr, u32, bool),
    scroll_discrete: unsafe extern "C" fn(Ptr, i32, i32),
    keyboard_key: unsafe extern "C" fn(Ptr, u32, bool),
    device_get_region: unsafe extern "C" fn(Ptr, usize) -> Ptr,
    region_get_x: unsafe extern "C" fn(Ptr) -> u32,
    region_get_y: unsafe extern "C" fn(Ptr) -> u32,
    region_get_width: unsafe extern "C" fn(Ptr) -> u32,
    region_get_height: unsafe extern "C" fn(Ptr) -> u32,
    unref: unsafe extern "C" fn(Ptr) -> Ptr,
}

fn symbol<T: Copy>(library: Ptr, name: &CStr) -> Result<T> {
    // SAFETY: `library` is a live dlopen handle and `name` is NUL-terminated.
    let pointer = unsafe { libc::dlsym(library, name.as_ptr()) };
    if pointer.is_null() {
        return Err(Error::unavailable(format!(
            "libei lacks {}",
            name.to_string_lossy()
        )));
    }
    // SAFETY: `T` is the function pointer type the symbol is declared with in libei.h.
    Ok(unsafe { std::mem::transmute_copy::<Ptr, T>(&pointer) })
}

impl Api {
    fn load() -> Result<Self> {
        // SAFETY: dlopen with a NUL-terminated library name.
        let library = unsafe { libc::dlopen(LIBRARY.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if library.is_null() {
            return Err(Error::unavailable("libei is not installed"));
        }
        let api = (|| {
            Ok(Self {
                library,
                new_sender: symbol(library, c"ei_new_sender")?,
                configure_name: symbol(library, c"ei_configure_name")?,
                setup_backend_fd: symbol(library, c"ei_setup_backend_fd")?,
                get_fd: symbol(library, c"ei_get_fd")?,
                dispatch: symbol(library, c"ei_dispatch")?,
                get_event: symbol(library, c"ei_get_event")?,
                event_get_type: symbol(library, c"ei_event_get_type")?,
                event_get_seat: symbol(library, c"ei_event_get_seat")?,
                event_get_device: symbol(library, c"ei_event_get_device")?,
                event_unref: symbol(library, c"ei_event_unref")?,
                seat_bind_capabilities: symbol(library, c"ei_seat_bind_capabilities")?,
                device_ref: symbol(library, c"ei_device_ref")?,
                device_unref: symbol(library, c"ei_device_unref")?,
                device_has_capability: symbol(library, c"ei_device_has_capability")?,
                device_start_emulating: symbol(library, c"ei_device_start_emulating")?,
                device_frame: symbol(library, c"ei_device_frame")?,
                now: symbol(library, c"ei_now")?,
                pointer_motion: symbol(library, c"ei_device_pointer_motion")?,
                pointer_motion_absolute: symbol(library, c"ei_device_pointer_motion_absolute")?,
                button_button: symbol(library, c"ei_device_button_button")?,
                scroll_discrete: symbol(library, c"ei_device_scroll_discrete")?,
                keyboard_key: symbol(library, c"ei_device_keyboard_key")?,
                device_get_region: symbol(library, c"ei_device_get_region")?,
                region_get_x: symbol(library, c"ei_region_get_x")?,
                region_get_y: symbol(library, c"ei_region_get_y")?,
                region_get_width: symbol(library, c"ei_region_get_width")?,
                region_get_height: symbol(library, c"ei_region_get_height")?,
                unref: symbol(library, c"ei_unref")?,
            })
        })();
        if api.is_err() {
            // SAFETY: the handle opened above, closed once on failure.
            unsafe { libc::dlclose(library) };
        }
        api
    }
}

/// A device the compositor made, and whether it is resumed for emulation.
struct Held {
    device: Ptr,
    emulating: bool,
}

/// One EIS connection and the devices the compositor made on it.
struct Eis {
    api: Api,
    ei: Ptr,
    want: c_int,
    devices: Vec<Held>,
    sequence: u32,
    _thread: PhantomData<*const ()>,
}

impl Eis {
    /// Speaks EI on `fd`, binds `want` on the seat the compositor offers, and waits for the
    /// device carrying `need`.
    fn open(fd: OwnedFd, want: c_int, need: c_int) -> Result<Self> {
        let api = Api::load()?;
        // SAFETY: a new sender context with no user data.
        let ei = unsafe { (api.new_sender)(std::ptr::null_mut()) };
        if ei.is_null() {
            // SAFETY: the handle `Api::load` opened, closed once.
            unsafe { libc::dlclose(api.library) };
            return Err(Error::backend("libei gave no context"));
        }
        let mut eis = Self {
            api,
            ei,
            want,
            devices: Vec::new(),
            sequence: 0,
            _thread: PhantomData,
        };
        // SAFETY: a live context and a NUL-terminated name.
        unsafe { (eis.api.configure_name)(eis.ei, c"Alluno".as_ptr()) };
        // SAFETY: libei takes ownership of the descriptor.
        if unsafe { (eis.api.setup_backend_fd)(eis.ei, fd.into_raw_fd()) } != 0 {
            return Err(Error::backend("the EIS socket refused the connection"));
        }
        let deadline = Instant::now() + SETUP_TIMEOUT;
        while eis.live(need).is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::unavailable(
                    "the compositor handed over no EIS device",
                ));
            }
            eis.wait(left)?;
        }
        Ok(eis)
    }

    /// The first resumed device with the capability `need`.
    fn live(&self, need: c_int) -> Option<Ptr> {
        self.devices
            .iter()
            .filter(|held| held.emulating)
            // SAFETY: a device this context holds a reference to.
            .find(|held| unsafe { (self.api.device_has_capability)(held.device, need) })
            .map(|held| held.device)
    }

    /// Waits up to `timeout` for the compositor, then handles what it sent.
    fn wait(&mut self, timeout: Duration) -> Result<()> {
        // SAFETY: a live context.
        let fd = unsafe { (self.api.get_fd)(self.ei) };
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = timeout.as_millis().min(i32::MAX as u128) as c_int;
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut poll, 1, millis) };
        self.pump()
    }

    /// Handles every event libei has, binding seats and taking devices as they come.
    fn pump(&mut self) -> Result<()> {
        // SAFETY: a live context.
        unsafe { (self.api.dispatch)(self.ei) };
        loop {
            // SAFETY: a live context; a non-null event is unreffed below.
            let event = unsafe { (self.api.get_event)(self.ei) };
            if event.is_null() {
                return Ok(());
            }
            // SAFETY: a live event.
            let kind = unsafe { (self.api.event_get_type)(event) };
            let outcome = self.handle(kind, event);
            // SAFETY: the event taken above, released once.
            unsafe { (self.api.event_unref)(event) };
            outcome?;
        }
    }

    fn handle(&mut self, kind: c_int, event: Ptr) -> Result<()> {
        match kind {
            EVENT_DISCONNECT => {
                self.release_devices();
                return Err(Error::backend("the compositor closed the EIS connection"));
            }
            EVENT_SEAT_ADDED => {
                let [a, b, c, d, e, f, g] = capability_list(self.want);
                // SAFETY: a seat event's seat, one capability per argument and a closing zero.
                unsafe {
                    let seat = (self.api.event_get_seat)(event);
                    (self.api.seat_bind_capabilities)(seat, a, b, c, d, e, f, g, 0 as c_int);
                }
            }
            EVENT_DEVICE_ADDED => {
                // SAFETY: a device event's device, referenced so it outlives the event.
                let device = unsafe { (self.api.device_ref)((self.api.event_get_device)(event)) };
                self.devices.push(Held {
                    device,
                    emulating: false,
                });
            }
            EVENT_DEVICE_RESUMED => {
                self.sequence = self.sequence.wrapping_add(1);
                let sequence = self.sequence;
                let start = self.api.device_start_emulating;
                if let Some(held) = self.held(event) {
                    // SAFETY: a held device the compositor just resumed.
                    unsafe { start(held.device, sequence) };
                    held.emulating = true;
                }
            }
            EVENT_DEVICE_PAUSED => {
                if let Some(held) = self.held(event) {
                    held.emulating = false;
                }
            }
            EVENT_DEVICE_REMOVED => {
                // SAFETY: a device event's device, compared by address only.
                let device = unsafe { (self.api.event_get_device)(event) };
                if let Some(index) = self.devices.iter().position(|held| held.device == device) {
                    let held = self.devices.remove(index);
                    // SAFETY: the reference taken when the device was added, released once.
                    unsafe { (self.api.device_unref)(held.device) };
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn held(&mut self, event: Ptr) -> Option<&mut Held> {
        // SAFETY: a device event's device, compared by address only.
        let device = unsafe { (self.api.event_get_device)(event) };
        self.devices.iter_mut().find(|held| held.device == device)
    }

    fn release_devices(&mut self) {
        for held in self.devices.drain(..) {
            // SAFETY: the reference taken when the device was added, released once.
            unsafe { (self.api.device_unref)(held.device) };
        }
    }

    /// The resumed device with the capability `need`, after taking in anything the compositor
    /// sent.
    fn device(&mut self, need: c_int) -> Result<Ptr> {
        self.pump()?;
        self.live(need)
            .ok_or_else(|| Error::backend("the compositor paused the EIS device"))
    }

    fn frame(&self, device: Ptr) {
        // SAFETY: a live context and device.
        unsafe { (self.api.device_frame)(device, (self.api.now)(self.ei)) };
    }

    /// The box around the device's regions, the span the absolute axis covers.
    fn extent(&self, device: Ptr) -> Option<Rect> {
        let mut regions = Vec::new();
        for index in 0.. {
            // SAFETY: a live device; a null region ends the list.
            let region = unsafe { (self.api.device_get_region)(device, index) };
            if region.is_null() {
                break;
            }
            // SAFETY: a live region of the device.
            let rect = unsafe {
                Rect {
                    x: (self.api.region_get_x)(region) as i32,
                    y: (self.api.region_get_y)(region) as i32,
                    width: (self.api.region_get_width)(region) as i32,
                    height: (self.api.region_get_height)(region) as i32,
                }
            };
            regions.push(rect);
        }
        union(regions)
    }
}

impl Drop for Eis {
    fn drop(&mut self) {
        self.release_devices();
        // SAFETY: the context made in `open`, released once, then the library closed.
        unsafe {
            (self.api.unref)(self.ei);
            libc::dlclose(self.api.library);
        }
    }
}

/// A keyboard the compositor makes over EIS.
pub struct EisKeyboard {
    eis: Eis,
}

impl EisKeyboard {
    /// Takes the compositor's keyboard on the EIS socket `fd`.
    pub fn open(fd: OwnedFd) -> Result<Self> {
        Ok(Self {
            eis: Eis::open(fd, CAP_KEYBOARD, CAP_KEYBOARD)?,
        })
    }
}

impl Keyboard for EisKeyboard {
    fn key(&mut self, key: Key, pressed: bool) -> Result<()> {
        let device = self.eis.device(CAP_KEYBOARD)?;
        // SAFETY: the live keyboard device.
        unsafe { (self.eis.api.keyboard_key)(device, u32::from(keymap::to_evdev(key)), pressed) };
        self.eis.frame(device);
        Ok(())
    }
}

/// A pointer the compositor makes over EIS, absolute across the regions it lists.
pub struct EisMouse {
    eis: Eis,
}

impl EisMouse {
    /// Takes the compositor's absolute pointer on the EIS socket `fd`.
    pub fn open(fd: OwnedFd) -> Result<Self> {
        let want = CAP_POINTER | CAP_POINTER_ABSOLUTE | CAP_BUTTON | CAP_SCROLL;
        Ok(Self {
            eis: Eis::open(fd, want, CAP_POINTER_ABSOLUTE)?,
        })
    }
}

impl Mouse for EisMouse {
    fn move_abs(&mut self, x: u16, y: u16) -> Result<()> {
        let device = self.eis.device(CAP_POINTER_ABSOLUTE)?;
        let extent = self
            .eis
            .extent(device)
            .ok_or_else(|| Error::unavailable("the compositor lists no EIS regions"))?;
        // SAFETY: the live pointer device, at a point inside its regions.
        unsafe {
            (self.eis.api.pointer_motion_absolute)(
                device,
                axis_point(x, extent.x, extent.width),
                axis_point(y, extent.y, extent.height),
            )
        };
        self.eis.frame(device);
        Ok(())
    }

    fn move_rel(&mut self, dx: i32, dy: i32) -> Result<()> {
        let device = self
            .eis
            .device(CAP_POINTER)
            .map_err(|_| Error::Unsupported)?;
        // SAFETY: the live pointer device, which moves relatively.
        unsafe { (self.eis.api.pointer_motion)(device, f64::from(dx), f64::from(dy)) };
        self.eis.frame(device);
        Ok(())
    }

    fn button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
        let code = button_code(button).ok_or(Error::Unsupported)?;
        let device = self.eis.device(CAP_BUTTON)?;
        // SAFETY: the live pointer device.
        unsafe { (self.eis.api.button_button)(device, u32::from(code), pressed) };
        self.eis.frame(device);
        Ok(())
    }

    fn wheel(&mut self, dx: i32, dy: i32) -> Result<()> {
        let device = self.eis.device(CAP_SCROLL)?;
        // SAFETY: the live pointer device.
        unsafe {
            (self.eis.api.scroll_discrete)(device, scroll_value(dx, false), scroll_value(dy, true))
        };
        self.eis.frame(device);
        Ok(())
    }
}
