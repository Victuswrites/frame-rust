//! Asynchronous Raw Input (`RIDEV_INPUTSINK`) mouse tracking and monitor-local
//! coordinate projection for wallpapers sitting behind desktop icons.

use std::mem::size_of;

use windows::Win32::Foundation::{HWND, LPARAM, POINT};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetClassNameW, GetCursorPos, RI_MOUSE_LEFT_BUTTON_DOWN,
    RI_MOUSE_LEFT_BUTTON_UP, RI_MOUSE_WHEEL, WindowFromPoint,
};

use crate::error::{Result, win32_err};
use crate::monitor::MonitorInfo;

/// HID Generic Desktop Page (`0x01`).
const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
/// HID Generic Mouse Usage (`0x02`).
const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;

/// Latest cursor position projected onto the matching monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorSnapshot {
    /// Device name of the monitor currently containing the cursor.
    pub monitor_device: String,
    /// Cursor position in virtual desktop screen pixels.
    pub screen_xy: (i32, i32),
    /// Cursor position in monitor-local physical pixels.
    pub local_px: (i32, i32),
    /// Normalized cursor position in `[0.0, 1.0] x [0.0, 1.0]`.
    pub normalized_xy: (f32, f32),
    /// Whether the top-level window under the cursor is a desktop host.
    pub over_desktop: bool,
}

/// Registers asynchronous background raw mouse input (`RIDEV_INPUTSINK`) on `observer_hwnd`.
///
/// Unlike `WH_MOUSE_LL`, Raw Input never blocks the system cursor thread and cannot be
/// silently detached by Windows' `LowLevelHooksTimeout`.
pub fn register_raw_mouse_input(observer_hwnd: HWND) -> Result<()> {
    let device = RAWINPUTDEVICE {
        usUsagePage: HID_USAGE_PAGE_GENERIC,
        usUsage: HID_USAGE_GENERIC_MOUSE,
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: observer_hwnd,
    };

    // SAFETY: `device` is a properly initialized single-element slice targeting `observer_hwnd`.
    unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) }
        .map_err(|e| win32_err("RegisterRawInputDevices", e))
}

/// Reads the current virtual cursor coordinates and projects them onto `monitors`,
/// updating `slot` in place to avoid allocating a `String` when the cursor stays on the same monitor.
pub fn sample_cursor_snapshot_into(slot: &mut Option<CursorSnapshot>, monitors: &[MonitorInfo]) {
    let mut pt = POINT::default();
    // SAFETY: `pt` is valid writable memory for `GetCursorPos`.
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        *slot = None;
        return;
    }

    let Some(mon) = monitors
        .iter()
        .find(|m| m.bounds.contains_point(pt.x, pt.y))
    else {
        *slot = None;
        return;
    };

    let over_desktop = is_point_over_desktop(pt);
    let local_x = pt.x - mon.bounds.left;
    let local_y = pt.y - mon.bounds.top;
    let w = mon.bounds.width().max(1) as f32;
    let h = mon.bounds.height().max(1) as f32;
    let norm_x = (local_x as f32 / w).clamp(0.0, 1.0);
    let norm_y = (local_y as f32 / h).clamp(0.0, 1.0);

    if let Some(existing) = slot.as_mut()
        && existing.monitor_device == mon.device_name
    {
        existing.screen_xy = (pt.x, pt.y);
        existing.local_px = (local_x, local_y);
        existing.normalized_xy = (norm_x, norm_y);
        existing.over_desktop = over_desktop;
    } else {
        *slot = Some(CursorSnapshot {
            monitor_device: mon.device_name.clone(),
            screen_xy: (pt.x, pt.y),
            local_px: (local_x, local_y),
            normalized_xy: (norm_x, norm_y),
            over_desktop,
        });
    }
}

/// Reads the current virtual cursor coordinates and projects them onto `monitors`.
#[must_use]
pub fn sample_cursor_snapshot(monitors: &[MonitorInfo]) -> Option<CursorSnapshot> {
    let mut out = None;
    sample_cursor_snapshot_into(&mut out, monitors);
    out
}

/// Pure projection of virtual screen `(x, y)` onto the containing monitor in `monitors`.
#[must_use]
pub fn project_cursor_to_monitors(
    screen_x: i32,
    screen_y: i32,
    over_desktop: bool,
    monitors: &[MonitorInfo],
) -> Option<CursorSnapshot> {
    let mon = monitors
        .iter()
        .find(|m| m.bounds.contains_point(screen_x, screen_y))?;

    let local_x = screen_x - mon.bounds.left;
    let local_y = screen_y - mon.bounds.top;
    let w = mon.bounds.width().max(1) as f32;
    let h = mon.bounds.height().max(1) as f32;
    let norm_x = (local_x as f32 / w).clamp(0.0, 1.0);
    let norm_y = (local_y as f32 / h).clamp(0.0, 1.0);

    Some(CursorSnapshot {
        monitor_device: mon.device_name.clone(),
        screen_xy: (screen_x, screen_y),
        local_px: (local_x, local_y),
        normalized_xy: (norm_x, norm_y),
        over_desktop,
    })
}

/// Samples the current and latched primary mouse button state via `GetAsyncKeyState(VK_LBUTTON)`.
///
/// Returns `(is_currently_down, pressed_since_last_poll)` so fast taps between wallpaper render
/// ticks are never missed.
#[must_use]
pub fn poll_left_mouse_button() -> (bool, bool) {
    // SAFETY: `GetAsyncKeyState` is a pure read-only Win32 key-state query taking a virtual-key code.
    let state = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) };
    let is_down = state < 0;
    let was_pressed = (state & 1) != 0;
    (is_down, was_pressed)
}

/// Decodes primary mouse button down/up transitions from a `WM_INPUT` message (`LPARAM`).
///
/// Returns `(left_down, left_up)` without allocating or blocking the Win32 input queue.
#[must_use]
pub fn decode_raw_mouse_buttons(lparam: LPARAM) -> (bool, bool) {
    let (down, up, _) = decode_raw_mouse(lparam);
    (down, up)
}

/// Primary button edges and signed vertical wheel delta in Windows units.
pub(crate) fn decode_raw_mouse(lparam: LPARAM) -> (bool, bool, i16) {
    let mut raw = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let hraw = HRAWINPUT(lparam.0 as *mut _);
    // SAFETY: `raw` is a properly aligned stack buffer large enough for `RAWINPUT`, and `hraw`
    // is the `HRAWINPUT` handle delivered with `WM_INPUT`.
    let written = unsafe {
        GetRawInputData(
            hraw,
            RID_INPUT,
            Some(std::ptr::from_mut(&mut raw).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if written == u32::MAX || written == 0 || raw.header.dwType != RIM_TYPEMOUSE.0 {
        return (false, false, 0);
    }
    // SAFETY: `raw.header.dwType == RIM_TYPEMOUSE.0` guarantees the `mouse` union field is active,
    // and `usButtonFlags` is valid for standard `RAWMOUSE` packets.
    let buttons = unsafe { raw.data.mouse.Anonymous.Anonymous };
    let flags = u32::from(buttons.usButtonFlags);
    let wheel = if flags & RI_MOUSE_WHEEL != 0 {
        buttons.usButtonData as i16
    } else {
        0
    };
    (
        flags & RI_MOUSE_LEFT_BUTTON_DOWN != 0,
        flags & RI_MOUSE_LEFT_BUTTON_UP != 0,
        wheel,
    )
}

#[inline]
fn utf16_eq_ascii(units: &[u16], ascii: &str) -> bool {
    let bytes = ascii.as_bytes();
    units.len() == bytes.len()
        && units
            .iter()
            .zip(bytes.iter())
            .all(|(&u, &b)| u == u16::from(b))
}

#[inline]
fn utf16_starts_with_ascii(units: &[u16], ascii: &str) -> bool {
    let bytes = ascii.as_bytes();
    units.len() >= bytes.len()
        && units
            .iter()
            .zip(bytes.iter())
            .all(|(&u, &b)| u == u16::from(b))
}

fn hwnd_is_desktop_class(hwnd: HWND) -> bool {
    let mut buf = [0u16; 128];
    // SAFETY: `buf` is valid writable UTF-16 memory for `GetClassNameW`.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    is_desktop_root(&buf[..len])
}

fn is_desktop_root(cls: &[u16]) -> bool {
    utf16_eq_ascii(cls, "WorkerW")
        || utf16_eq_ascii(cls, "Progman")
        || utf16_starts_with_ascii(cls, "FrameRustWallpaperWindow")
        || utf16_starts_with_ascii(cls, "FrameRustSynthetic24h2_")
}

pub(crate) fn is_point_over_desktop(pt: POINT) -> bool {
    // SAFETY: `WindowFromPoint` returns the window under `pt` (or null).
    let hwnd = unsafe { WindowFromPoint(pt) };
    if hwnd.0.is_null() {
        return false;
    }
    // Explorer folders and other apps also use SysListView32 and DirectUIHWND.
    // Only accept children rooted at a desktop host, never a folder's client area.
    // SAFETY: hwnd is a non-null window returned by WindowFromPoint.
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    !root.0.is_null() && hwnd_is_desktop_class(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::PixelRect;

    #[test]
    fn projects_negative_monitor_cursor_coordinates_accurately() {
        let monitors = vec![
            MonitorInfo {
                device_name: "LEFT".to_string(),
                handle: 1,
                bounds: PixelRect::new(-1920, 0, 0, 1080),
                work_area: PixelRect::new(-1920, 0, 0, 1080),
                dpi_x: 96,
                dpi_y: 96,
                is_primary: false,
            },
            MonitorInfo {
                device_name: "PRIMARY".to_string(),
                handle: 2,
                bounds: PixelRect::new(0, 0, 2560, 1440),
                work_area: PixelRect::new(0, 0, 2560, 1440),
                dpi_x: 144,
                dpi_y: 144,
                is_primary: true,
            },
        ];

        let left_snap = project_cursor_to_monitors(-960, 540, true, &monitors)
            .expect("should hit left monitor");
        assert_eq!(left_snap.monitor_device, "LEFT");
        assert_eq!(left_snap.local_px, (960, 540));
        assert!((left_snap.normalized_xy.0 - 0.5).abs() < 1e-4);
        assert!((left_snap.normalized_xy.1 - 0.5).abs() < 1e-4);

        let right_snap = project_cursor_to_monitors(1280, 720, false, &monitors)
            .expect("should hit primary monitor");
        assert_eq!(right_snap.monitor_device, "PRIMARY");
        assert!(!right_snap.over_desktop);
    }

    #[test]
    fn accepts_desktop_roots_but_not_explorer_or_shared_controls() {
        let check = |name: &str| is_desktop_root(&name.encode_utf16().collect::<Vec<_>>());
        assert!(check("Progman"));
        assert!(check("WorkerW"));
        assert!(check("FrameRustWallpaperWindow_1"));
        assert!(check("FrameRustSynthetic24h2_1"));
        assert!(!check("CabinetWClass"));
        assert!(!check("DirectUIHWND"));
        assert!(!check("SysListView32"));
        assert!(!check("Chrome_WidgetWin_1"));
    }
}
