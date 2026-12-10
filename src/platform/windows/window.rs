//! The viewer window: borderless fullscreen (exactly covering the monitor, so DWM can use
//! independent flip), normal windowed mode with a dark title bar, or a borderless window at
//! the capture's native size (Lossless Scaling upscale modes). Never exclusive fullscreen.
//!
//! The window procedure does almost nothing itself: input goes straight to the render
//! thread (which owns the UI), everything else is queued for the app's main loop.
use crate::core::hotkeys::{Key, Mods};
use std::cell::{Cell, RefCell};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, BeginPaint, DEVMODEW, ENUM_CURRENT_SETTINGS, EndPaint, EnumDisplaySettingsW, GetMonitorInfoW, GetStockObject, HBRUSH, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTONULL, MONITORINFO, MONITORINFOEXW, MonitorFromRect, MonitorFromWindow, PAINTSTRUCT, ScreenToClient,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_CONTROL, VK_F4, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR, w};

pub const CLASS_NAME: PCWSTR = w!("Zero.Viewer");
pub const TITLE: PCWSTR = w!("Zero");
/// Posted by the render thread when the cursor auto-hide state changes.
pub const WM_APP_CURSOR: u32 = WM_APP + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowMode {
    /// Borderless, exactly the monitor rectangle.
    Fullscreen,
    /// Normal window with title bar (remembered rect).
    Windowed,
    /// Borderless at the capture's native size, centered (Lossless Scaling upscale).
    Native(u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InputEvent {
    Move(f32, f32),
    Button { x: f32, y: f32, down: bool },
    DoubleClick { x: f32, y: f32 },
    Wheel { x: f32, y: f32, delta: f32 },
    Key { key: Key, mods: Mods, repeat: bool },
    Leave,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinEvent {
    Close,
    /// Move/resize finished (remember the windowed rect).
    SaveRect,
    DisplayChanged,
    DpiChanged(u32),
}

/// Callbacks into the app (they must only send messages / set events, never re-enter Win32).
pub struct WndLink {
    pub on_input: Box<dyn Fn(InputEvent)>,
    pub on_resize: Box<dyn Fn(u32, u32)>,
    pub on_redraw: Box<dyn Fn()>,
    pub cursor_hidden: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

thread_local! {
    static LINK: RefCell<Option<WndLink>> = const { RefCell::new(None) };
    static EVENTS: RefCell<Vec<WinEvent>> = const { RefCell::new(Vec::new()) };
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    static REGISTERED: Cell<bool> = const { Cell::new(false) };
}

pub fn set_link(link: Option<WndLink>) {
    LINK.with(|l| *l.borrow_mut() = link);
}

pub fn take_events() -> Vec<WinEvent> {
    EVENTS.with(|e| std::mem::take(&mut *e.borrow_mut()))
}

fn push(ev: WinEvent) {
    EVENTS.with(|e| e.borrow_mut().push(ev));
}

fn with_link(f: impl FnOnce(&WndLink)) {
    LINK.with(|l| {
        if let Ok(g) = l.try_borrow() {
            if let Some(link) = g.as_ref() {
                f(link);
            }
        }
    });
}

fn cursor_hidden() -> bool {
    let mut h = false;
    with_link(|l| h = l.cursor_hidden.load(std::sync::atomic::Ordering::Relaxed));
    h
}

fn apply_cursor(hidden: bool) {
    unsafe {
        if hidden {
            SetCursor(None);
        } else if let Ok(c) = LoadCursorW(None, IDC_ARROW) {
            SetCursor(Some(c));
        }
    }
}

fn xy(lp: LPARAM) -> (f32, f32) {
    ((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32)
}

/// Map a Win32 virtual-key code to a core `Key`.
pub fn vk_to_key(vk: u16) -> Option<Key> {
    Some(match vk {
        0x41..=0x5A | 0x30..=0x39 => Key::Char(vk as u8 as char),
        0x60..=0x69 => Key::Char((b'0' + (vk - 0x60) as u8) as char),
        0x70..=0x87 => Key::F((vk - 0x6F) as u8),
        0x1B => Key::Escape,
        0x20 => Key::Space,
        0x0D => Key::Enter,
        0x09 => Key::Tab,
        0x08 => Key::Backspace,
        0x2E => Key::Delete,
        0x2D => Key::Insert,
        0x24 => Key::Home,
        0x23 => Key::End,
        0x21 => Key::PageUp,
        0x22 => Key::PageDown,
        0x25 => Key::Left,
        0x26 => Key::Up,
        0x27 => Key::Right,
        0x28 => Key::Down,
        0x2C => Key::PrintScreen,
        0x13 => Key::Pause,
        0xBC => Key::Comma,
        0xBE => Key::Period,
        0xBD | 0x6D => Key::Minus,
        0xBB | 0x6B => Key::Equals,
        _ => return None,
    })
}

pub fn current_mods() -> Mods {
    unsafe {
        let down = |vk: u16| GetKeyState(vk as i32) < 0;
        Mods { ctrl: down(VK_CONTROL.0), alt: down(VK_MENU.0), shift: down(VK_SHIFT.0), meta: down(VK_LWIN.0) || down(VK_RWIN.0) }
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CLOSE => {
                push(WinEvent::Close);
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                with_link(|l| (l.on_redraw)());
                LRESULT(0)
            }
            WM_SIZE => {
                if wp.0 as u32 != SIZE_MINIMIZED {
                    let (w, h) = ((lp.0 & 0xffff) as u32, ((lp.0 >> 16) & 0xffff) as u32);
                    with_link(|l| (l.on_resize)(w, h));
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if !TRACKING.with(|t| t.get()) {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    if TrackMouseEvent(&mut tme).is_ok() {
                        TRACKING.with(|t| t.set(true));
                    }
                }
                let (x, y) = xy(lp);
                with_link(|l| (l.on_input)(InputEvent::Move(x, y)));
                LRESULT(0)
            }
            0x02A3 => {
                // WM_MOUSELEAVE (lives in Win32_UI_Controls, not enabled)
                TRACKING.with(|t| t.set(false));
                with_link(|l| (l.on_input)(InputEvent::Leave));
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                SetCapture(hwnd);
                let (x, y) = xy(lp);
                let ev = if msg == WM_LBUTTONDBLCLK { InputEvent::DoubleClick { x, y } } else { InputEvent::Button { x, y, down: true } };
                with_link(|l| (l.on_input)(ev));
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let _ = ReleaseCapture();
                let (x, y) = xy(lp);
                with_link(|l| (l.on_input)(InputEvent::Button { x, y, down: false }));
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let (sx, sy) = xy(lp);
                let mut pt = POINT { x: sx as i32, y: sy as i32 };
                let _ = ScreenToClient(hwnd, &mut pt);
                let delta = ((wp.0 >> 16) & 0xffff) as i16 as f32 / 120.0;
                with_link(|l| (l.on_input)(InputEvent::Wheel { x: pt.x as f32, y: pt.y as f32, delta }));
                LRESULT(0)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = wp.0 as u16;
                let repeat = (lp.0 >> 30) & 1 == 1;
                if let Some(key) = vk_to_key(vk) {
                    let mods = current_mods();
                    with_link(|l| (l.on_input)(InputEvent::Key { key, mods, repeat }));
                }
                if msg == WM_SYSKEYDOWN && vk == VK_F4.0 {
                    return DefWindowProcW(hwnd, msg, wp, lp); // Alt+F4
                }
                LRESULT(0)
            }
            WM_SYSCHAR => LRESULT(0), // no beep / menu on Alt+key
            WM_SETCURSOR => {
                if (lp.0 & 0xffff) as u32 == HTCLIENT {
                    apply_cursor(cursor_hidden());
                    LRESULT(1)
                } else {
                    DefWindowProcW(hwnd, msg, wp, lp)
                }
            }
            WM_APP_CURSOR => {
                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok() && WindowFromPoint(pt) == hwnd {
                    apply_cursor(cursor_hidden());
                }
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let mmi = lp.0 as *mut MINMAXINFO;
                if !mmi.is_null() {
                    (*mmi).ptMinTrackSize = POINT { x: 320, y: 180 };
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let style = WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32);
                if style.contains(WS_CAPTION) {
                    let r = &*(lp.0 as *const RECT);
                    let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                }
                push(WinEvent::DpiChanged(((wp.0 >> 16) & 0xffff) as u32));
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                push(WinEvent::DisplayChanged);
                LRESULT(0)
            }
            WM_EXITSIZEMOVE => {
                push(WinEvent::SaveRect);
                LRESULT(0)
            }
            WM_SYSCOMMAND => {
                let cmd = (wp.0 & 0xFFF0) as u32;
                if cmd == 0xF140 || cmd == SC_MONITORPOWER || cmd == SC_KEYMENU { // 0xF140 = SC_SCREENSAVE
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn register_class() -> windows::core::Result<()> {
    if REGISTERED.with(|r| r.get()) {
        return Ok(());
    }
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS | CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            // Icon resource 1 embedded by build.rs (assets/zero.rc); fall back to the stock icon.
            hIcon: LoadIconW(Some(hinst.into()), PCWSTR(1 as *const u16)).or_else(|_| LoadIconW(None, IDI_APPLICATION)).unwrap_or_default(),
            hIconSm: LoadImageW(Some(hinst.into()), PCWSTR(1 as *const u16), IMAGE_ICON, GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON), LR_DEFAULTCOLOR)
                .map(|h| HICON(h.0))
                .unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            return Err(windows::core::Error::from_thread());
        }
    }
    REGISTERED.with(|r| r.set(true));
    Ok(())
}

/// Create the (hidden) viewer window. Call `apply_mode` then `show`.
pub fn create() -> windows::core::Result<HWND> {
    register_class()?;
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            TITLE,
            WS_POPUP,
            -32000,
            -32000,
            16,
            16,
            None,
            None,
            Some(hinst.into()),
            None,
        )?;
        set_dark_title(hwnd, true);
        Ok(hwnd)
    }
}

pub fn set_dark_title(hwnd: HWND, dark: bool) {
    let v = BOOL::from(dark);
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &v as *const BOOL as *const _, std::mem::size_of::<BOOL>() as u32);
    }
}

fn monitor_info(hwnd: HWND) -> MONITORINFOEXW {
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let _ = GetMonitorInfoW(mon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO);
        mi
    }
}

/// Full monitor rectangle (physical pixels) of the monitor the window is on.
pub fn monitor_rect(hwnd: HWND) -> RECT {
    monitor_info(hwnd).monitorInfo.rcMonitor
}

/// Refresh rate of the window's monitor (Hz), 60 if unknown.
pub fn refresh_hz(hwnd: HWND) -> u32 {
    let mi = monitor_info(hwnd);
    let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    let ok = unsafe { EnumDisplaySettingsW(PCWSTR(mi.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool();
    if ok && dm.dmDisplayFrequency > 1 { dm.dmDisplayFrequency } else { 60 }
}

pub fn dpi_scale(hwnd: HWND) -> f32 {
    let d = unsafe { GetDpiForWindow(hwnd) };
    if d == 0 { 1.0 } else { d as f32 / 96.0 }
}

/// Default windowed rect: 1280x720 client (DPI scaled, at most 80% of the work area), centered.
pub fn default_windowed_rect(hwnd: HWND) -> RECT {
    let work = monitor_info(hwnd).monitorInfo.rcWork;
    let s = dpi_scale(hwnd);
    let (ww, wh) = (work.right - work.left, work.bottom - work.top);
    let mut cw = (1280.0 * s) as i32;
    let mut ch = (720.0 * s) as i32;
    if cw > ww * 8 / 10 {
        cw = ww * 8 / 10;
        ch = cw * 9 / 16;
    }
    if ch > wh * 8 / 10 {
        ch = wh * 8 / 10;
        cw = ch * 16 / 9;
    }
    let mut r = RECT { left: 0, top: 0, right: cw, bottom: ch };
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut r, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE(0), GetDpiForWindow(hwnd).max(96));
    }
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let x = work.left + (ww - w) / 2;
    let y = work.top + (wh - h) / 2;
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

/// A remembered rect is usable if it has a sane size and lies on some monitor.
pub fn rect_is_visible(r: &RECT) -> bool {
    r.right - r.left >= 200 && r.bottom - r.top >= 120 && unsafe { !MonitorFromRect(r, MONITOR_DEFAULTTONULL).is_invalid() }
}

/// Current outer rect if the window is in normal windowed state (not min/maximised, has a caption).
pub fn windowed_rect(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let style = WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32);
        if !style.contains(WS_CAPTION) || IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        Some(r)
    }
}

pub fn apply_mode(hwnd: HWND, mode: WindowMode, windowed: RECT, topmost: bool) {
    let mon = monitor_rect(hwnd);
    let (mw, mh) = (mon.right - mon.left, mon.bottom - mon.top);
    let (style, r) = match mode {
        WindowMode::Fullscreen => (WS_POPUP | WS_VISIBLE, mon),
        WindowMode::Windowed => (WS_OVERLAPPEDWINDOW | WS_VISIBLE, windowed),
        WindowMode::Native(w, h) => {
            let (w, h) = ((w as i32).min(mw), (h as i32).min(mh));
            let x = mon.left + (mw - w) / 2;
            let y = mon.top + (mh - h) / 2;
            (WS_POPUP | WS_VISIBLE, RECT { left: x, top: y, right: x + w, bottom: y + h })
        }
    };
    unsafe {
        SetWindowLongPtrW(hwnd, GWL_STYLE, style.0 as isize);
        let _ = SetWindowPos(
            hwnd,
            Some(if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST }),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOOWNERZORDER,
        );
    }
}

pub fn set_topmost(hwnd: HWND, on: bool) {
    unsafe {
        let _ = SetWindowPos(hwnd, Some(if on { HWND_TOPMOST } else { HWND_NOTOPMOST }), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

/// Bring the window to the foreground even when Zero is a background process
/// (attach to the foreground thread's input queue for the call, the documented workaround).
pub fn focus(hwnd: HWND) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        if !IsWindowVisible(hwnd).as_bool() {
            // The launcher's STARTUPINFO (hidden start) swallowed the first show: repeat it.
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let fg = GetForegroundWindow();
        let fg_tid = GetWindowThreadProcessId(fg, None);
        let me = GetCurrentThreadId();
        let attached = fg_tid != 0 && fg_tid != me && AttachThreadInput(me, fg_tid, true).as_bool();
        let _ = SetForegroundWindow(hwnd);
        let _ = BringWindowToTop(hwnd);
        if attached {
            let _ = AttachThreadInput(me, fg_tid, false);
        }
    }
}

pub fn destroy(hwnd: HWND) {
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vk_mapping() {
        assert_eq!(vk_to_key(0x7A), Some(Key::F(11)));
        assert_eq!(vk_to_key(0x51), Some(Key::Char('Q')));
        assert_eq!(vk_to_key(0xBC), Some(Key::Comma));
        assert_eq!(vk_to_key(0x63), Some(Key::Char('3')));
        assert_eq!(vk_to_key(0x10), None);
    }
}
