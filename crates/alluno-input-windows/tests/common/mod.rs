//! Helpers for the hardware suites: the HID devices Windows lists, an overlapped HID handle that
//! reads and writes whole reports, the pointer devices Windows knows, and a window that records the
//! pointer and mouse messages it receives.

#![allow(dead_code)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::Once;
use std::time::{Duration, Instant};

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_DRP_LOCATION_INFORMATION, CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
    CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT, CM_Get_DevNode_Registry_PropertyW,
    CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW, CM_Get_Device_Interface_List_SizeW,
    CM_Get_Device_Interface_ListW, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData, HidD_GetAttributes,
    HidD_GetHidGuid, HidD_GetPreparsedData, HidP_GetCaps, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, RECT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::UI::Controls::POINTER_DEVICE_INFO;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::Pointer::{GetPointerDevices, GetPointerType};
use windows::Win32::UI::Input::{GetRawInputDeviceInfoW, RIDI_DEVICENAME};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics, IDC_ARROW,
    LoadCursorW, MSG, PM_REMOVE, POINTER_INPUT_TYPE, PeekMessageW, RegisterClassW,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, TranslateMessage,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_POINTERDOWN, WM_POINTERUP, WM_POINTERUPDATE, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::{GUID, PCWSTR, w};

/// Polls `done` every 20 ms until it answers true or `timeout` passes.
pub fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Makes this process per-monitor DPI aware, so every coordinate below is in physical pixels.
pub fn physical_pixels() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}

fn interface_paths(interface: &GUID) -> Vec<Vec<u16>> {
    unsafe {
        let mut len = 0u32;
        if CM_Get_Device_Interface_List_SizeW(
            &mut len,
            interface,
            PCWSTR::null(),
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        ) != CR_SUCCESS
            || len == 0
        {
            return Vec::new();
        }
        let mut buf = vec![0u16; len as usize];
        if CM_Get_Device_Interface_ListW(
            interface,
            PCWSTR::null(),
            &mut buf,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        ) != CR_SUCCESS
        {
            return Vec::new();
        }
        buf.split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(|s| {
                let mut path = s.to_vec();
                path.push(0);
                path
            })
            .collect()
    }
}

/// How many present USB devices report `location` as their location.
pub fn usb_devices_located_at(location: &str) -> usize {
    let filter = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0u32;
    unsafe {
        if CM_Get_Device_ID_List_SizeW(&mut len, w!("USB"), filter) != CR_SUCCESS || len == 0 {
            return 0;
        }
        let mut ids = vec![0u16; len as usize];
        if CM_Get_Device_ID_ListW(w!("USB"), &mut ids, filter) != CR_SUCCESS {
            return 0;
        }
        ids.split(|&c| c == 0)
            .filter(|id| !id.is_empty())
            .filter(|id| {
                let mut id = id.to_vec();
                id.push(0);
                let mut node = 0u32;
                if CM_Locate_DevNodeW(&mut node, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_NORMAL)
                    != CR_SUCCESS
                {
                    return false;
                }
                let mut text = [0u16; 256];
                let mut size = size_of_val(&text) as u32;
                CM_Get_DevNode_Registry_PropertyW(
                    node,
                    CM_DRP_LOCATION_INFORMATION,
                    None,
                    Some(text.as_mut_ptr().cast()),
                    &mut size,
                    0,
                ) == CR_SUCCESS
                    && String::from_utf16_lossy(&text[..(size as usize / 2).saturating_sub(1)])
                        == location
            })
            .count()
    }
}

/// One HID interface Windows lists, with the vendor and product it answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidDevice {
    pub path: Vec<u16>,
    pub vendor: u16,
    pub product: u16,
}

/// Every HID interface present now.
pub fn hid_devices() -> Vec<HidDevice> {
    let guid = unsafe { HidD_GetHidGuid() };
    interface_paths(&guid)
        .into_iter()
        .filter_map(|path| {
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(path.as_ptr()),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            }
            .ok()?;
            let mut attributes = HIDD_ATTRIBUTES {
                Size: size_of::<HIDD_ATTRIBUTES>() as u32,
                ..Default::default()
            };
            let answered = unsafe { HidD_GetAttributes(handle, &mut attributes) };
            unsafe {
                let _ = CloseHandle(handle);
            }
            answered.then_some(HidDevice {
                path,
                vendor: attributes.VendorID,
                product: attributes.ProductID,
            })
        })
        .collect()
}

/// The HID interfaces with this vendor and product.
pub fn hid_matching(vendor: u16, product: u16) -> Vec<HidDevice> {
    hid_devices()
        .into_iter()
        .filter(|device| device.vendor == vendor && device.product == product)
        .collect()
}

/// An open HID interface that reads and writes whole reports.
pub struct HidHandle {
    handle: HANDLE,
    event: HANDLE,
    pub input_len: usize,
    pub output_len: usize,
}

impl HidHandle {
    /// Opens the interface for reading and writing and reads its report lengths.
    pub fn open(path: &[u16]) -> windows::core::Result<Self> {
        unsafe {
            let handle = CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                None,
            )?;
            let mut preparsed = PHIDP_PREPARSED_DATA::default();
            let mut caps = HIDP_CAPS::default();
            if HidD_GetPreparsedData(handle, &mut preparsed) {
                if HidP_GetCaps(preparsed, &mut caps) != HIDP_STATUS_SUCCESS {
                    caps = HIDP_CAPS::default();
                }
                let _ = HidD_FreePreparsedData(preparsed);
            }
            let event = CreateEventW(None, true, false, PCWSTR::null())?;
            Ok(Self {
                handle,
                event,
                input_len: usize::from(caps.InputReportByteLength),
                output_len: usize::from(caps.OutputReportByteLength),
            })
        }
    }

    /// The next input report, or `None` when none arrives within `timeout`.
    pub fn read(&self, timeout: Duration) -> Option<Vec<u8>> {
        let mut buffer = vec![0u8; self.input_len.max(1)];
        let mut overlapped = OVERLAPPED {
            hEvent: self.event,
            ..Default::default()
        };
        let mut read = 0u32;
        unsafe {
            if let Err(err) = ReadFile(self.handle, Some(&mut buffer), None, Some(&mut overlapped))
                && err.code() != ERROR_IO_PENDING.to_hresult()
            {
                return None;
            }
            if WaitForSingleObject(self.event, timeout.as_millis() as u32) != WAIT_OBJECT_0 {
                let _ = CancelIoEx(self.handle, Some(&overlapped));
                let _ = GetOverlappedResult(self.handle, &overlapped, &mut read, true);
                return None;
            }
            GetOverlappedResult(self.handle, &overlapped, &mut read, false).ok()?;
        }
        buffer.truncate(read as usize);
        Some(buffer)
    }

    /// Reads reports until one starts with `expected` or `timeout` passes.
    pub fn read_until(&self, timeout: Duration, expected: &[u8]) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(report) = self.read(deadline.saturating_duration_since(Instant::now()))
                && report.starts_with(expected)
            {
                return Some(report);
            }
        }
        None
    }

    /// Writes one output report, padded with zeros to the device's output length.
    pub fn write(&self, report: &[u8]) -> windows::core::Result<()> {
        let mut buffer = report.to_vec();
        buffer.resize(self.output_len.max(report.len()), 0);
        let mut overlapped = OVERLAPPED {
            hEvent: self.event,
            ..Default::default()
        };
        let mut written = 0u32;
        unsafe {
            if let Err(err) = WriteFile(self.handle, Some(&buffer), None, Some(&mut overlapped))
                && err.code() != ERROR_IO_PENDING.to_hresult()
            {
                return Err(err);
            }
            GetOverlappedResult(self.handle, &overlapped, &mut written, true)
        }
    }
}

impl Drop for HidHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
            let _ = CloseHandle(self.event);
        }
    }
}

/// The rectangle of a monitor in physical pixels.
pub fn monitor_rect(monitor: HMONITOR) -> RECT {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = GetMonitorInfoW(monitor, &mut info);
    }
    info.rcMonitor
}

/// The primary monitor.
pub fn primary_monitor() -> HMONITOR {
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
}

/// The virtual desktop, every monitor's union, in physical pixels.
pub fn virtual_desktop() -> RECT {
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        RECT {
            left,
            top,
            right: left + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: top + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

/// The centre of a rectangle.
pub fn centre(rect: RECT) -> POINT {
    POINT {
        x: (rect.left + rect.right) / 2,
        y: (rect.top + rect.bottom) / 2,
    }
}

/// A point in `rect` as the 0..=65535 coordinates a digitiser spanning `rect` reports.
pub fn axis_of(point: POINT, rect: RECT) -> (u16, u16) {
    let scale = |value: i32, low: i32, high: i32| {
        (i64::from(value - low) * 65535 / i64::from((high - low - 1).max(1))).clamp(0, 65535) as u16
    };
    (
        scale(point.x, rect.left, rect.right),
        scale(point.y, rect.top, rect.bottom),
    )
}

/// Every pointer device Windows knows now.
pub fn pointer_devices() -> Vec<POINTER_DEVICE_INFO> {
    let mut count = 0u32;
    unsafe {
        if GetPointerDevices(&mut count, None).is_err() {
            return Vec::new();
        }
        let mut list = vec![POINTER_DEVICE_INFO::default(); count as usize];
        if GetPointerDevices(&mut count, Some(list.as_mut_ptr())).is_err() {
            return Vec::new();
        }
        list.truncate(count as usize);
        list
    }
}

/// The interface path of the HID device behind a pointer device, upper-cased.
pub fn path_of(device: &POINTER_DEVICE_INFO) -> String {
    let mut len = 0u32;
    unsafe { GetRawInputDeviceInfoW(Some(device.device), RIDI_DEVICENAME, None, &mut len) };
    let mut name = vec![0u16; len as usize];
    let written = unsafe {
        GetRawInputDeviceInfoW(
            Some(device.device),
            RIDI_DEVICENAME,
            Some(name.as_mut_ptr().cast()),
            &mut len,
        )
    };
    name.truncate(name.iter().position(|&c| c == 0).unwrap_or(name.len()));
    if written == u32::MAX {
        name.clear();
    }
    String::from_utf16_lossy(&name).to_uppercase()
}

/// The interface paths of the HID devices with this vendor and product, upper-cased.
pub fn hid_paths(vendor: u16, product: u16) -> Vec<String> {
    hid_matching(vendor, product)
        .into_iter()
        .map(|device| {
            let end = device
                .path
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(device.path.len());
            String::from_utf16_lossy(&device.path[..end]).to_uppercase()
        })
        .collect()
}

/// One message the recording window received, at screen coordinates for pointer messages and
/// client coordinates for mouse messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub message: u32,
    pub pointer: Option<POINTER_INPUT_TYPE>,
    pub x: i32,
    pub y: i32,
}

thread_local! {
    static SEEN: RefCell<Vec<Seen>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "system" fn record(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if matches!(
        message,
        WM_POINTERDOWN | WM_POINTERUP | WM_POINTERUPDATE | WM_LBUTTONDOWN | WM_LBUTTONUP
    ) {
        let x = i32::from((lparam.0 & 0xFFFF) as u16 as i16);
        let y = i32::from(((lparam.0 >> 16) & 0xFFFF) as u16 as i16);
        let pointer = matches!(message, WM_POINTERDOWN | WM_POINTERUP | WM_POINTERUPDATE)
            .then(|| {
                let mut kind = POINTER_INPUT_TYPE::default();
                unsafe { GetPointerType((wparam.0 & 0xFFFF) as u32, &mut kind) }
                    .ok()
                    .map(|_| kind)
            })
            .flatten();
        SEEN.with(|seen| {
            seen.borrow_mut().push(Seen {
                message,
                pointer,
                x,
                y,
            })
        });
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// A topmost window that records what reaches it, centred on a point.
pub struct Recorder {
    hwnd: HWND,
    pub rect: RECT,
}

impl Recorder {
    /// Opens a `size` square window centred on `point`.
    pub fn at(point: POINT, size: i32) -> Self {
        physical_pixels();
        static CLASS: Once = Once::new();
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }
            .expect("this module")
            .into();
        CLASS.call_once(|| unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(record),
                hInstance: instance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("AllunoInputHardwareTest"),
                ..Default::default()
            };
            RegisterClassW(&class);
        });
        let rect = RECT {
            left: point.x - size / 2,
            top: point.y - size / 2,
            right: point.x - size / 2 + size,
            bottom: point.y - size / 2 + size,
        };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("AllunoInputHardwareTest"),
                w!("Alluno input test"),
                WS_POPUP | WS_VISIBLE,
                rect.left,
                rect.top,
                size,
                size,
                None,
                None,
                Some(instance),
                None::<*const c_void>,
            )
        }
        .expect("the recording window opens");
        let recorder = Self { hwnd, rect };
        recorder.pump(Duration::from_millis(300));
        SEEN.with(|seen| seen.borrow_mut().clear());
        recorder
    }

    /// Pumps this thread's messages for `time` and hands back what the window recorded.
    pub fn pump(&self, time: Duration) -> Vec<Seen> {
        let deadline = Instant::now() + time;
        while Instant::now() < deadline {
            let mut msg = MSG::default();
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        SEEN.with(|seen| seen.borrow_mut().drain(..).collect())
    }

    /// Pumps until a recorded message satisfies `wanted` or `timeout` passes.
    pub fn wait_for(&self, timeout: Duration, wanted: impl Fn(&Seen) -> bool) -> Option<Seen> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let mut batch = self.pump(Duration::from_millis(50));
            if let Some(at) = batch.iter().position(&wanted) {
                let later = batch.split_off(at + 1);
                SEEN.with(|seen| {
                    seen.borrow_mut().splice(0..0, later);
                });
                return batch.pop();
            }
        }
        None
    }

    /// Whether a screen point lies inside the window.
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.rect.left && x < self.rect.right && y >= self.rect.top && y < self.rect.bottom
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
        self.pump(Duration::from_millis(50));
    }
}
