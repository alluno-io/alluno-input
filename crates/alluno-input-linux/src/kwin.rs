//! KDE Plasma's own input path: KWin's fake input protocol, which KWin hands to a client that is
//! not sandboxed without asking anyone. Positions are logical coordinates across every output,
//! and keys go through KWin's keyboard, so the session's layout applies.

use std::marker::PhantomData;

use alluno_input_core::{Error, Key, Keyboard, Mouse, MouseButton, Result};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input as fake_input;

use crate::devices::button_code;
use crate::keymap;
use crate::wayland::{Session, axis_point};

/// The fake input interface.
const INTERFACE: &str = "org_kde_kwin_fake_input";
/// One wheel notch in axis units, what libinput reports for a click of a real wheel.
pub const WHEEL_STEP: f64 = 15.0;

/// Whether KWin offers fake input with absolute motion and keys.
pub(crate) fn offered(session: &Session) -> bool {
    session.offers(INTERFACE, 4)
}

fn open(min_version: u32) -> Result<(Session, fake_input::OrgKdeKwinFakeInput)> {
    let session = Session::open()?;
    if !session.offers(INTERFACE, min_version) {
        return Err(Error::unavailable("KWin offers no fake input here"));
    }
    let input: fake_input::OrgKdeKwinFakeInput = session
        .globals
        .bind(&session.queue.handle(), min_version..=5, ())
        .map_err(Error::backend)?;
    input.authenticate("Alluno".into(), "remote control".into());
    session.flush()?;
    Ok((session, input))
}

/// The axis value KWin takes for `notches` of the wheel on one axis, where positive notches are
/// right and up and a positive value scrolls right and down.
pub fn wheel_value(notches: i32, vertical: bool) -> f64 {
    let value = f64::from(notches) * WHEEL_STEP;
    if vertical { -value } else { value }
}

/// A keyboard through KWin's fake input.
pub struct KwinKeyboard {
    session: Session,
    input: fake_input::OrgKdeKwinFakeInput,
    _thread: PhantomData<*const ()>,
}

impl KwinKeyboard {
    /// Asks KWin for fake input.
    pub fn open() -> Result<Self> {
        let (session, input) = open(4)?;
        Ok(Self {
            session,
            input,
            _thread: PhantomData,
        })
    }
}

impl Keyboard for KwinKeyboard {
    fn key(&mut self, key: Key, pressed: bool) -> Result<()> {
        self.input
            .keyboard_key(u32::from(keymap::to_evdev(key)), u32::from(pressed));
        self.session.flush()
    }
}

/// A mouse through KWin's fake input.
pub struct KwinMouse {
    session: Session,
    input: fake_input::OrgKdeKwinFakeInput,
    _thread: PhantomData<*const ()>,
}

impl KwinMouse {
    /// Asks KWin for fake input.
    pub fn open() -> Result<Self> {
        let (session, input) = open(3)?;
        Ok(Self {
            session,
            input,
            _thread: PhantomData,
        })
    }
}

impl Mouse for KwinMouse {
    fn move_abs(&mut self, x: u16, y: u16) -> Result<()> {
        self.session.refresh();
        let extent = self
            .session
            .extent()
            .ok_or_else(|| Error::unavailable("KWin lists no outputs"))?;
        self.input.pointer_motion_absolute(
            axis_point(x, extent.x, extent.width),
            axis_point(y, extent.y, extent.height),
        );
        self.session.flush()
    }

    fn move_rel(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.input.pointer_motion(f64::from(dx), f64::from(dy));
        self.session.flush()
    }

    fn button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
        let code = button_code(button).ok_or(Error::Unsupported)?;
        self.input.button(u32::from(code), u32::from(pressed));
        self.session.flush()
    }

    fn wheel(&mut self, dx: i32, dy: i32) -> Result<()> {
        if dy != 0 {
            self.input.axis(0, wheel_value(dy, true));
        }
        if dx != 0 {
            self.input.axis(1, wheel_value(dx, false));
        }
        self.session.flush()
    }
}
