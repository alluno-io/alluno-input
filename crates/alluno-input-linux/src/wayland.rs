//! The Wayland session the injecting thread speaks to: finding the compositor's socket, the
//! globals it offers, and where its outputs sit in its logical space, which the 0..=65535 axis
//! spans.

use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use alluno_input_core::{Error, Result};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_callback, wl_keyboard, wl_output, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1 as xdg_manager, zxdg_output_v1 as xdg_output,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1 as keyboard_manager,
    zwp_virtual_keyboard_v1 as virtual_keyboard,
};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input as fake_input;
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1 as pointer_manager, zwlr_virtual_pointer_v1 as virtual_pointer,
};

pub const WAYLAND_MISSING: &str = "no Wayland compositor answers in this session";
/// How long closing a session waits for the compositor to take in what was sent.
const SETTLE_TIMEOUT: Duration = Duration::from_millis(250);

/// A rectangle in the compositor's logical space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width, at least 1.
    pub width: i32,
    /// Height, at least 1.
    pub height: i32,
}

/// The box around every rect, the span the absolute axis covers.
pub fn union(rects: impl IntoIterator<Item = Rect>) -> Option<Rect> {
    rects
        .into_iter()
        .filter(|rect| rect.width > 0 && rect.height > 0)
        .reduce(|a, b| {
            let left = a.x.min(b.x);
            let top = a.y.min(b.y);
            let right = (a.x + a.width).max(b.x + b.width);
            let bottom = (a.y + a.height).max(b.y + b.height);
            Rect {
                x: left,
                y: top,
                width: right - left,
                height: bottom - top,
            }
        })
}

/// The logical coordinate the axis value `value` lands on along a span of `len` from `start`:
/// the floor the host's rounded-up mapping expects, so the intended pixel is hit.
pub fn axis_point(value: u16, start: i32, len: i32) -> f64 {
    if len <= 1 {
        return f64::from(start);
    }
    let point = (u64::from(value) * (len as u64 - 1)) / 65535;
    f64::from(start) + point as f64
}

/// The Wayland display: `WAYLAND_DISPLAY`, else the first `wayland-N` socket in the runtime
/// directory, which a service started without the session's environment still finds.
pub fn display_name() -> Option<String> {
    if let Some(name) = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|name| !name.is_empty())
    {
        return Some(name);
    }
    let runtime = std::env::var("XDG_RUNTIME_DIR").ok()?;
    let mut sockets: Vec<String> = std::fs::read_dir(runtime)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| {
            name.strip_prefix("wayland-")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect();
    sockets.sort();
    sockets.into_iter().next()
}

fn connect() -> Result<Connection> {
    let name = display_name().ok_or_else(|| Error::unavailable(WAYLAND_MISSING))?;
    let path = if name.starts_with('/') {
        PathBuf::from(name)
    } else {
        let runtime =
            std::env::var("XDG_RUNTIME_DIR").map_err(|_| Error::unavailable(WAYLAND_MISSING))?;
        PathBuf::from(runtime).join(name)
    };
    let socket = UnixStream::connect(path).map_err(|_| Error::unavailable(WAYLAND_MISSING))?;
    Connection::from_socket(socket).map_err(|_| Error::unavailable(WAYLAND_MISSING))
}

/// One output as the compositor describes it.
#[derive(Debug, Default)]
pub(crate) struct OutputInfo {
    name: u32,
    id: u32,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
}

/// The keymap the seat's keyboard is using.
pub(crate) struct SeatKeymap {
    pub(crate) format: u32,
    pub(crate) fd: OwnedFd,
    pub(crate) size: u32,
}

/// What the session's events fill in.
#[derive(Default)]
pub(crate) struct State {
    outputs: Vec<OutputInfo>,
    seat_has_keyboard: bool,
    settled: bool,
    pub(crate) keymap: Option<SeatKeymap>,
}

/// One connection to the compositor, with the outputs' logical layout kept current.
pub(crate) struct Session {
    connection: Connection,
    pub(crate) queue: EventQueue<State>,
    pub(crate) state: State,
    pub(crate) globals: GlobalList,
    xdg: Option<xdg_manager::ZxdgOutputManagerV1>,
    bound: Vec<u32>,
}

impl Session {
    /// Connects and reads the outputs' layout.
    pub(crate) fn open() -> Result<Self> {
        let connection = connect()?;
        let (globals, queue) = registry_queue_init::<State>(&connection).map_err(Error::backend)?;
        let xdg = globals.bind(&queue.handle(), 1..=3, ()).ok();
        let mut session = Self {
            connection,
            queue,
            state: State::default(),
            globals,
            xdg,
            bound: Vec::new(),
        };
        session.bind_outputs();
        session.roundtrip()?;
        Ok(session)
    }

    /// Whether the compositor offers `interface` at `version` or later.
    pub(crate) fn offers(&self, interface: &str, version: u32) -> bool {
        self.globals.contents().with_list(|list| {
            list.iter()
                .any(|g| g.interface == interface && g.version >= version)
        })
    }

    fn bind_outputs(&mut self) {
        let qh = self.queue.handle();
        let fresh: Vec<(u32, u32)> = self.globals.contents().with_list(|list| {
            list.iter()
                .filter(|g| g.interface == "wl_output" && !self.bound.contains(&g.name))
                .map(|g| (g.name, g.version))
                .collect()
        });
        for (name, version) in fresh {
            let output: wl_output::WlOutput =
                self.globals.registry().bind(name, version.min(4), &qh, ());
            let id = output.id().protocol_id();
            self.state.outputs.push(OutputInfo {
                name,
                id,
                ..OutputInfo::default()
            });
            if let Some(xdg) = &self.xdg {
                xdg.get_xdg_output(&output, &qh, id);
            }
            self.bound.push(name);
        }
    }

    /// Waits for the compositor to answer everything sent so far.
    pub(crate) fn roundtrip(&mut self) -> Result<()> {
        self.queue
            .roundtrip(&mut self.state)
            .map(|_| ())
            .map_err(Error::backend)
    }

    /// Sends what is queued.
    pub(crate) fn flush(&self) -> Result<()> {
        self.connection.flush().map_err(Error::backend)
    }

    /// Takes in whatever the compositor sent without waiting, binding outputs that appeared.
    pub(crate) fn refresh(&mut self) {
        let _ = self.queue.dispatch_pending(&mut self.state);
        if let Some(guard) = self.queue.prepare_read() {
            let _ = guard.read();
        }
        let _ = self.queue.dispatch_pending(&mut self.state);
        let live: Vec<u32> = self
            .globals
            .contents()
            .with_list(|list| list.iter().map(|g| g.name).collect());
        self.bound.retain(|name| live.contains(name));
        if self.globals.contents().with_list(|list| {
            list.iter()
                .any(|g| g.interface == "wl_output" && !self.bound.contains(&g.name))
        }) {
            self.bind_outputs();
            let _ = self.roundtrip();
        }
    }

    /// The box around every output in logical space.
    pub(crate) fn extent(&self) -> Option<Rect> {
        union(self.state.outputs.iter().filter_map(|output| {
            let (x, y) = output.position?;
            let (width, height) = output.size?;
            Some(Rect {
                x,
                y,
                width,
                height,
            })
        }))
    }

    /// Asks `seat` for its keyboard, when it has one, so its keymap arrives.
    pub(crate) fn watch_keymap(&mut self, seat: &wl_seat::WlSeat) -> Result<()> {
        self.roundtrip()?;
        if self.state.seat_has_keyboard {
            seat.get_keyboard(&self.queue.handle(), ());
            self.roundtrip()?;
        }
        Ok(())
    }

    /// The seat, for the protocols that name one.
    pub(crate) fn seat(&self) -> Option<wl_seat::WlSeat> {
        self.globals.bind(&self.queue.handle(), 1..=7, ()).ok()
    }

    /// Waits, at most `timeout`, for the compositor to answer a sync, so everything sent before
    /// it has been read.
    fn settle(&mut self, timeout: Duration) {
        self.state.settled = false;
        self.connection.display().sync(&self.queue.handle(), ());
        let deadline = Instant::now() + timeout;
        while !self.state.settled {
            if self.flush().is_err() {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            if let Some(guard) = self.queue.prepare_read() {
                let mut poll = libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let millis = left.as_millis().min(i32::MAX as u128) as i32;
                // SAFETY: one valid pollfd for the connection's socket.
                if unsafe { libc::poll(&mut poll, 1, millis) } > 0 && guard.read().is_err() {
                    return;
                }
            }
            if self.queue.dispatch_pending(&mut self.state).is_err() {
                return;
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.settle(SETTLE_TIMEOUT);
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.settled = true;
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            state.outputs.retain(|output| output.name != name);
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = output.id().protocol_id();
        let Some(info) = state.outputs.iter_mut().find(|info| info.id == id) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } if info.position.is_none() => {
                info.position = Some((x, y));
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) && info.size.is_none() => {
                info.size = Some((width, height));
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_manager::ZxdgOutputManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &xdg_manager::ZxdgOutputManagerV1,
        _: xdg_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<xdg_output::ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &xdg_output::ZxdgOutputV1,
        event: xdg_output::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.outputs.iter_mut().find(|info| info.id == *id) else {
            return;
        };
        match event {
            xdg_output::Event::LogicalPosition { x, y } => info.position = Some((x, y)),
            xdg_output::Event::LogicalSize { width, height } => info.size = Some((width, height)),
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            state.seat_has_keyboard = capabilities.contains(wl_seat::Capability::Keyboard);
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap {
            format: WEnum::Value(format),
            fd,
            size,
        } = event
        {
            state.keymap = Some(SeatKeymap {
                format: format.into(),
                fd,
                size,
            });
        }
    }
}

impl Dispatch<fake_input::OrgKdeKwinFakeInput, ()> for State {
    fn event(
        _: &mut Self,
        _: &fake_input::OrgKdeKwinFakeInput,
        _: fake_input::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<pointer_manager::ZwlrVirtualPointerManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &pointer_manager::ZwlrVirtualPointerManagerV1,
        _: pointer_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<virtual_pointer::ZwlrVirtualPointerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &virtual_pointer::ZwlrVirtualPointerV1,
        _: virtual_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<keyboard_manager::ZwpVirtualKeyboardManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &keyboard_manager::ZwpVirtualKeyboardManagerV1,
        _: keyboard_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<virtual_keyboard::ZwpVirtualKeyboardV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &virtual_keyboard::ZwpVirtualKeyboardV1,
        _: virtual_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
