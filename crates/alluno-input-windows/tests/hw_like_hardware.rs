//! Guards the claim that keyboard and mouse input from the AllunoInput filters and the AllunoVHID
//! bus arrives the way a real keyboard and mouse do, where games and anti-cheat look: low-level
//! hooks must see no injected flag and no extra-info marker, and raw input must name a device.
//! `SendInput` is checked alongside, since it must show both marks, or the checks see nothing.
//! Needs the filters, the bus and a desktop session; for each way in it presses Left and Right
//! Ctrl (Shift pressed five times in a row brings up the Sticky Keys prompt), nudges the pointer,
//! moves it onto its own small window, clicks and scrolls there.
//! Run: cargo test -p alluno-input-windows --test hw_like_hardware -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "windows")]

mod common;

use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::time::Duration;

use alluno_input_core::{Host, Key, Keyboard, Mouse, MouseButton, Options};
use alluno_input_windows::Input;
use common::{axis_of, physical_pixels, virtual_desktop};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow,
    GetMessageW, GetWindowRect, GetWindowThreadProcessId, HC_ACTION, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED, LLKHF_UP, LLMHF_INJECTED,
    LLMHF_LOWER_IL_INJECTED, MSG, MSLLHOOKSTRUCT, PostThreadMessageW, RegisterClassW, SetCursorPos,
    SetWindowsHookExW, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_INPUT, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::w;

const LEFT_CONTROL: u32 = 0xA2;
const RIGHT_CONTROL: u32 = 0xA3;
const CONTROL: u16 = 0x11;
const RAW_E0: u16 = 0x02;
const RAW_LEFT_DOWN: u16 = 0x0001;
const RAW_LEFT_UP: u16 = 0x0002;
const RAW_WHEEL: u16 = 0x0400;
const SETTLE: Duration = Duration::from_millis(500);
const STEP: Duration = Duration::from_millis(40);

/// One event as a hook or raw input saw it.
#[derive(Debug, Clone, Copy)]
enum Seen {
    HookKey {
        vk: u32,
        flags: u32,
        extra: usize,
    },
    HookMouse {
        message: u32,
        flags: u32,
        extra: usize,
    },
    RawKey {
        vk: u16,
        flags: u16,
        device: usize,
        extra: u32,
    },
    RawMouse {
        buttons: u16,
        device: usize,
        extra: u32,
    },
}

static SEEN: Mutex<Vec<Seen>> = Mutex::new(Vec::new());

fn record(seen: Seen) {
    if let Ok(mut list) = SEEN.lock() {
        list.push(seen);
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        record(Seen::HookKey {
            vk: event.vkCode,
            flags: event.flags.0,
            extra: event.dwExtraInfo,
        });
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let event = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        record(Seen::HookMouse {
            message: wparam.0 as u32,
            flags: event.flags,
            extra: event.dwExtraInfo,
        });
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_INPUT {
        let header = size_of::<RAWINPUTHEADER>() as u32;
        let mut size = 0u32;
        let handle = HRAWINPUT(lparam.0 as _);
        unsafe {
            GetRawInputData(handle, RID_INPUT, None, &mut size, header);
        }
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let read = unsafe {
            GetRawInputData(
                handle,
                RID_INPUT,
                Some(buffer.as_mut_ptr().cast()),
                &mut size,
                header,
            )
        };
        if read == size && size as usize >= size_of::<RAWINPUTHEADER>() {
            let raw = unsafe { &*(buffer.as_ptr() as *const RAWINPUT) };
            let device = raw.header.hDevice.0 as usize;
            if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
                let keyboard = unsafe { raw.data.keyboard };
                record(Seen::RawKey {
                    vk: keyboard.VKey,
                    flags: keyboard.Flags,
                    device,
                    extra: keyboard.ExtraInformation,
                });
            } else if raw.header.dwType == RIM_TYPEMOUSE.0 {
                let mouse = unsafe { raw.data.mouse };
                record(Seen::RawMouse {
                    buttons: unsafe { mouse.Anonymous.Anonymous.usButtonFlags },
                    device,
                    extra: mouse.ulExtraInformation,
                });
            }
        }
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// Runs `body` on a thread of its own that pumps messages until [`Watcher`] ends it, and hands
/// back the thread id and what `body` returned.
fn pumping<T: Send + 'static>(
    body: impl FnOnce() -> T + Send + 'static,
) -> (u32, T, std::thread::JoinHandle<()>) {
    let (ready, started) = channel();
    let joined = std::thread::spawn(move || unsafe {
        let _ = ready.send((GetCurrentThreadId(), body()));
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            DispatchMessageW(&message);
        }
    });
    let (thread, value) = started
        .recv_timeout(Duration::from_secs(5))
        .expect("the thread starts");
    (thread, value, joined)
}

/// Both low-level hooks on a thread of their own, and on another a small window, on top but never
/// in front (Windows skips a low-level keyboard hook while its own process's window is in front),
/// that takes raw input in the background and gives the clicks somewhere harmless to land.
struct Watcher {
    threads: Vec<(u32, std::thread::JoinHandle<()>)>,
    target: POINT,
}

impl Watcher {
    fn start() -> Self {
        physical_pixels();
        let (hooks, (), hooks_joined) = pumping(|| unsafe {
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), None, 0)
                .expect("the keyboard hook");
            SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0).expect("the mouse hook");
        });
        let (window, target, window_joined) = pumping(|| unsafe {
            let instance = GetModuleHandleW(None).expect("this module").into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: w!("AllunoLikeHardware"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let window = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("AllunoLikeHardware"),
                w!("Alluno like hardware"),
                WS_POPUP | WS_VISIBLE,
                200,
                200,
                240,
                240,
                None,
                None,
                Some(instance),
                None,
            )
            .expect("a window");
            let devices = [
                RAWINPUTDEVICE {
                    usUsagePage: 1,
                    usUsage: 6,
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: window,
                },
                RAWINPUTDEVICE {
                    usUsagePage: 1,
                    usUsage: 2,
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: window,
                },
            ];
            RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32)
                .expect("raw input registers");
            let mut rect = RECT::default();
            let _ = GetWindowRect(window, &mut rect);
            POINT {
                x: (rect.left + rect.right) / 2,
                y: (rect.top + rect.bottom) / 2,
            }
        });
        std::thread::sleep(SETTLE);
        Self {
            threads: vec![(hooks, hooks_joined), (window, window_joined)],
            target,
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        for (thread, joined) in self.threads.drain(..) {
            unsafe {
                let _ = PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = joined.join();
        }
    }
}

/// Everything one way in produces: Left and Right Ctrl pressed and released, a nudge there
/// and back, an absolute move onto the watcher's window where it takes one, a left click and a
/// scroll up and down.
fn send(
    keyboard: &mut dyn Keyboard,
    mouse: &mut dyn Mouse,
    target: POINT,
    absolute: bool,
) -> Vec<Seen> {
    unsafe {
        let _ = SetCursorPos(target.x, target.y);
    }
    std::thread::sleep(SETTLE);
    let mut front = 0u32;
    unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut front));
    }
    assert_ne!(
        front,
        std::process::id(),
        "a window of this test is in front, where Windows hides keys from its hook"
    );
    SEEN.lock().unwrap().clear();
    for key in [Key::ControlLeft, Key::ControlRight] {
        keyboard.key(key, true).expect("a key down");
        std::thread::sleep(STEP);
        keyboard.key(key, false).expect("a key up");
        std::thread::sleep(STEP);
    }
    mouse.move_rel(1, 0).expect("a nudge");
    std::thread::sleep(STEP);
    mouse.move_rel(-1, 0).expect("a nudge back");
    std::thread::sleep(STEP);
    if absolute {
        let (x, y) = axis_of(target, virtual_desktop());
        mouse.move_abs(x, y).expect("an absolute move");
        std::thread::sleep(STEP);
    }
    mouse.button(MouseButton::Left, true).expect("a press");
    std::thread::sleep(STEP);
    mouse.button(MouseButton::Left, false).expect("a release");
    std::thread::sleep(STEP);
    mouse.wheel(0, 1).expect("a scroll up");
    std::thread::sleep(STEP);
    mouse.wheel(0, -1).expect("a scroll down");
    std::thread::sleep(SETTLE);
    SEEN.lock().unwrap().clone()
}

/// Every way `seen` fails to pass for hardware, or, when `injected`, to show both marks.
fn wrong(name: &str, seen: &[Seen], injected: bool) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut fail = |what: String| wrong.push(format!("{name}: {what}"));
    let key_mask = (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED).0;
    let move_mask = LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED;
    let ours_key = |vk: u32| vk == LEFT_CONTROL || vk == RIGHT_CONTROL;
    let ours_raw = |vk: u16| vk == CONTROL;
    for vk in [LEFT_CONTROL, RIGHT_CONTROL] {
        for up in [false, true] {
            let found = seen.iter().any(|event| {
                matches!(event, Seen::HookKey { vk: own, flags, .. }
                    if *own == vk && (flags & LLKHF_UP.0 != 0) == up)
            });
            if !found {
                fail(format!(
                    "no hooked {vk:#x} {}",
                    if up { "up" } else { "down" }
                ));
            }
        }
    }
    let right_ctrl_extended = seen.iter().any(|event| {
        matches!(event, Seen::HookKey { vk: RIGHT_CONTROL, flags, .. } if flags & LLKHF_EXTENDED.0 != 0)
    });
    if !right_ctrl_extended {
        fail("Right Ctrl never arrived as an extended key".into());
    }
    for message in [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEWHEEL] {
        let found = seen
            .iter()
            .any(|event| matches!(event, Seen::HookMouse { message: own, .. } if *own == message));
        if !found {
            fail(format!("no hooked mouse message {message:#x}"));
        }
    }
    for (side, e0) in [("Left", false), ("Right", true)] {
        let found = seen.iter().any(|event| {
            matches!(event, Seen::RawKey { vk: CONTROL, flags, .. } if (flags & RAW_E0 != 0) == e0)
        });
        if !found {
            fail(format!("raw input never saw {side} Ctrl"));
        }
    }
    for flag in [RAW_LEFT_DOWN, RAW_LEFT_UP, RAW_WHEEL] {
        let found = seen
            .iter()
            .any(|event| matches!(event, Seen::RawMouse { buttons, .. } if buttons & flag != 0));
        if !found {
            fail(format!("no raw mouse button flag {flag:#x}"));
        }
    }
    for event in seen {
        let marked = match *event {
            Seen::HookKey { vk, flags, extra } if ours_key(vk) => {
                Some((flags & key_mask != 0, extra != 0))
            }
            Seen::HookMouse { flags, extra, .. } => Some((flags & move_mask != 0, extra != 0)),
            Seen::RawKey {
                vk, device, extra, ..
            } if ours_raw(vk) => Some((device == 0, extra != 0)),
            Seen::RawMouse { device, extra, .. } => Some((device == 0, extra != 0)),
            _ => None,
        };
        if let Some((marked, extra)) = marked
            && (marked != injected || extra)
        {
            fail(format!("{event:?}, injected should be {injected}"));
        }
    }
    wrong
}

fn report(name: &str, seen: &[Seen]) {
    let hooked_keys = seen
        .iter()
        .filter(|event| matches!(event, Seen::HookKey { .. }))
        .count();
    let hooked_mouse = seen
        .iter()
        .filter(|event| matches!(event, Seen::HookMouse { .. }))
        .count();
    let raw = seen.len() - hooked_keys - hooked_mouse;
    println!("{name}: {hooked_keys} hooked keys, {hooked_mouse} hooked mouse events, {raw} raw");
    for event in seen {
        println!("   {event:?}");
    }
}

#[test]
#[ignore = "requires the AllunoInput filters, the AllunoVHID bus and a desktop session"]
fn keyboard_and_mouse_from_the_drivers_arrive_like_hardware() {
    let watcher = Watcher::start();
    let input = Input::open(Options::default()).expect("the host opens");
    let mut problems = Vec::new();

    let mut keyboard = input.kernel_keyboard().expect("the keyboard filter");
    let mut mouse = input.kernel_mouse().expect("the mouse filter");
    let seen = send(keyboard.as_mut(), mouse.as_mut(), watcher.target, true);
    report("filters", &seen);
    problems.extend(wrong("filters", &seen, false));

    let mut keyboard = input.bus_keyboard().expect("the bus keyboard");
    let mut mouse = input.bus_mouse().expect("the bus mouse");
    std::thread::sleep(Duration::from_secs(2));
    let seen = send(keyboard.as_mut(), mouse.as_mut(), watcher.target, false);
    report("bus", &seen);
    problems.extend(wrong("bus", &seen, false));
    drop(keyboard);
    drop(mouse);

    let mut keyboard = input.user_keyboard().expect("SendInput");
    let mut mouse = input.user_mouse().expect("SendInput");
    let seen = send(keyboard.as_mut(), mouse.as_mut(), watcher.target, true);
    report("SendInput", &seen);
    problems.extend(wrong("SendInput", &seen, true));

    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
