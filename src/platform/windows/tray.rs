//! Notification-area (tray) icon with menu: Open, Settings, Pause auto-launch, Quit.
//! Runs on its own thread with its own hidden window; commands are delivered through the
//! callback. OWNER: Windows audio/system agent.
//!
//! * The icon is a monochrome "0" ring drawn at the system small-icon size (white on a dark
//!   taskbar, near-black on a light one; dimmed while auto-launch is paused). It is redrawn
//!   when the Windows theme changes.
//! * Left click (or Enter on the focused icon) = Open; right click = menu.
//! * The icon is re-added when Explorer restarts ("TaskbarCreated") and retried every 2 s if
//!   the taskbar is not ready yet (early at login).
//! * `set_paused` / `set_tooltip` / `notify` only post a message, so they are cheap and safe
//!   from any thread. Dropping the `Tray` removes the icon and joins the thread (unless the
//!   drop happens on the tray thread itself, e.g. inside the callback).
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{JoinHandle, ThreadId};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIIF_NOSOUND, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW,
    GetMessageW, GetSystemMetrics, HICON, ICONINFO, IDI_APPLICATION, KillTimer, LoadIconW, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED,
    MSG, MSGFLT_ALLOW, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SM_CXSMICON, SM_MENUDROPALIGNMENT,
    SetForegroundWindow, SetMenuDefaultItem, SetTimer, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTALIGN,
    TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_NULL, WM_SETTINGCHANGE, WM_TIMER,
    WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    Open,
    Settings,
    TogglePauseAutoLaunch,
    Quit,
}

const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_TRAY_PAUSED: u32 = WM_APP + 2;
const WM_TRAY_TIP: u32 = WM_APP + 3;
const WM_TRAY_NOTIFY: u32 = WM_APP + 4;
const WM_TRAY_EXIT: u32 = WM_APP + 5;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const ICON_ID: u32 = 1;
const RETRY_TIMER: usize = 1;
const ID_OPEN: usize = 1;
const ID_SETTINGS: usize = 2;
const ID_PAUSE: usize = 3;
const ID_QUIT: usize = 4;

/// State shared between the public handle and the tray thread.
struct Shared {
    tooltip: Mutex<String>,
    notes: Mutex<Vec<(String, String)>>,
    paused: AtomicBool,
    /// Mirrors whether the icon is currently in the notification area.
    added: AtomicBool,
}

pub struct Tray {
    hwnd: isize,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    thread_id: ThreadId,
}

impl Tray {
    /// Create the tray icon. `on_command` is called on the tray thread.
    pub fn spawn(on_command: Box<dyn Fn(TrayCommand) + Send + Sync>) -> Result<Tray, String> {
        let shared = Arc::new(Shared { tooltip: Mutex::new("Zero".into()), notes: Mutex::new(Vec::new()), paused: AtomicBool::new(false), added: AtomicBool::new(false) });
        let on_command: Arc<dyn Fn(TrayCommand) + Send + Sync> = Arc::from(on_command);
        let (tx, rx) = mpsc::sync_channel::<Result<isize, String>>(1);
        let sh = shared.clone();
        let th = std::thread::Builder::new()
            .name("zero-tray".into())
            .spawn(move || tray_thread(sh, on_command, tx))
            .map_err(|e| format!("tray thread: {e}"))?;
        let thread_id = th.thread().id();
        match rx.recv() {
            Ok(Ok(hwnd)) => Ok(Tray { hwnd, shared, thread: Some(th), thread_id }),
            Ok(Err(e)) => {
                let _ = th.join();
                Err(e)
            }
            Err(_) => {
                let _ = th.join();
                Err("tray thread exited during start-up".into())
            }
        }
    }

    fn post(&self, msg: u32, wparam: usize) {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), msg, WPARAM(wparam), LPARAM(0));
        }
    }

    /// Update the check mark of "Pause auto-launch" (the icon is dimmed while paused).
    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Release);
        self.post(WM_TRAY_PAUSED, 0);
    }

    /// Tooltip, e.g. "Zero - watching for signal".
    pub fn set_tooltip(&self, text: &str) {
        if let Ok(mut t) = self.shared.tooltip.lock() {
            if *t == text {
                return;
            }
            *t = text.to_string();
        }
        self.post(WM_TRAY_TIP, 0);
    }

    /// True while the icon is shown in the notification area (false e.g. while Explorer restarts).
    pub fn icon_visible(&self) -> bool {
        self.shared.added.load(Ordering::Acquire)
    }

    /// Show a balloon/toast notification (optional, best effort, silent).
    pub fn notify(&self, title: &str, body: &str) {
        if let Ok(mut n) = self.shared.notes.lock() {
            n.push((title.to_string(), body.to_string()));
        }
        self.post(WM_TRAY_NOTIFY, 0);
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.post(WM_TRAY_EXIT, 0);
        if std::thread::current().id() != self.thread_id
            && let Some(t) = self.thread.take() {
                let _ = t.join();
            }
    }
}

// ---------------------------------------------------------------------------------------------
// Tray thread
// ---------------------------------------------------------------------------------------------

struct State {
    hwnd: HWND,
    shared: Arc<Shared>,
    on_command: Arc<dyn Fn(TrayCommand) + Send + Sync>,
    icon: HICON,
    icon_owned: bool,
    taskbar_created: u32,
    added: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Run `f` on the tray state. Never panics on re-entrancy (a window message delivered while a
/// Shell/menu call is in progress): the nested call is simply skipped.
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| match s.try_borrow_mut() {
        Ok(mut g) => g.as_mut().map(f),
        Err(_) => None,
    })
}

fn tray_thread(shared: Arc<Shared>, on_command: Arc<dyn Fn(TrayCommand) + Send + Sync>, tx: mpsc::SyncSender<Result<isize, String>>) {
    unsafe {
        let hinst = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(e) => {
                let _ = tx.send(Err(format!("GetModuleHandle: {e}")));
                return;
            }
        };
        let class = w!("ZeroTrayWindow");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        // Fails harmlessly with "class already exists" when a second Tray is created.
        RegisterClassExW(&wc);
        let hwnd = match CreateWindowExW(WS_EX_TOOLWINDOW, class, w!("Zero tray"), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst.into()), None) {
            Ok(h) => h,
            Err(e) => {
                let _ = tx.send(Err(format!("tray window: {e}")));
                return;
            }
        };
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        if taskbar_created != 0 {
            // Needed only if Zero ever runs elevated; harmless otherwise.
            let _ = windows::Win32::UI::WindowsAndMessaging::ChangeWindowMessageFilterEx(hwnd, taskbar_created, MSGFLT_ALLOW, None);
        }
        let (icon, icon_owned) = make_icon(false);
        STATE.with(|s| {
            *s.borrow_mut() = Some(State { hwnd, shared, on_command, icon, icon_owned, taskbar_created, added: false });
        });
        add_icon();
        let _ = tx.send(Ok(hwnd.0 as isize));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        STATE.with(|s| {
            if let Some(st) = s.borrow_mut().take()
                && st.icon_owned {
                    let _ = DestroyIcon(st.icon);
                }
        });
    }
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let mut n = 0;
    for c in s.encode_utf16() {
        if n + 1 >= dst.len() {
            break;
        }
        dst[n] = c;
        n += 1;
    }
    if let Some(z) = dst.get_mut(n) {
        *z = 0;
    }
}

fn base_nid(st: &State) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: st.hwnd, uID: ICON_ID, ..Default::default() }
}

fn full_nid(st: &State) -> NOTIFYICONDATAW {
    let mut nid = base_nid(st);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    nid.uCallbackMessage = WM_TRAY_ICON;
    nid.hIcon = st.icon;
    let tip = st.shared.tooltip.lock().map(|t| t.clone()).unwrap_or_default();
    copy_wide(&mut nid.szTip, &tip);
    nid
}

/// NIM_ADD + NOTIFYICON_VERSION_4; on failure retry every 2 s (taskbar not up yet).
fn add_icon() {
    with_state(|st| unsafe {
        let mut nid = full_nid(st);
        let mut ok = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
        if !ok {
            // Maybe it survived (e.g. a TaskbarCreated race): modify instead.
            ok = Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool();
        }
        if ok {
            nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
            st.added = true;
            st.shared.added.store(true, Ordering::Release);
            let _ = KillTimer(Some(st.hwnd), RETRY_TIMER);
        } else {
            st.added = false;
            st.shared.added.store(false, Ordering::Release);
            SetTimer(Some(st.hwnd), RETRY_TIMER, 2000, None);
        }
    });
}

fn modify(tip: bool, icon: bool) {
    with_state(|st| {
        if !st.added {
            return;
        }
        let mut nid = full_nid(st);
        nid.uFlags = NIF_SHOWTIP;
        if tip {
            nid.uFlags |= NIF_TIP;
        }
        if icon {
            nid.uFlags |= NIF_ICON;
        }
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    });
}

fn rebuild_icon() {
    with_state(|st| {
        let (icon, owned) = make_icon(st.shared.paused.load(Ordering::Acquire));
        if st.icon_owned {
            unsafe {
                let _ = DestroyIcon(st.icon);
            }
        }
        st.icon = icon;
        st.icon_owned = owned;
    });
    modify(false, true);
}

fn show_notes() {
    with_state(|st| {
        let notes = st.shared.notes.lock().map(|mut n| std::mem::take(&mut *n)).unwrap_or_default();
        if !st.added {
            return;
        }
        for (title, body) in notes {
            let mut nid = base_nid(st);
            nid.uFlags = NIF_INFO | NIF_SHOWTIP;
            copy_wide(&mut nid.szInfoTitle, &title);
            copy_wide(&mut nid.szInfo, if body.is_empty() { " " } else { &body });
            nid.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND;
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }
    });
}

fn remove_icon() {
    with_state(|st| {
        if st.added {
            let nid = base_nid(st);
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            st.added = false;
            st.shared.added.store(false, Ordering::Release);
        }
    });
}

fn dispatch(cmd: TrayCommand) {
    // Clone the callback out so no RefCell borrow is held while user code runs.
    if let Some(cb) = with_state(|st| st.on_command.clone()) {
        cb(cmd);
    }
}

fn show_menu(x: i32, y: i32) {
    let Some((hwnd, paused)) = with_state(|st| (st.hwnd, st.shared.paused.load(Ordering::Acquire))) else { return };
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, ID_OPEN, w!("Open"));
        let _ = AppendMenuW(menu, MF_STRING, ID_SETTINGS, w!("Settings"));
        let _ = AppendMenuW(menu, MF_STRING | if paused { MF_CHECKED } else { MF_UNCHECKED }, ID_PAUSE, w!("Pause auto-launch"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Quit"));
        let _ = SetMenuDefaultItem(menu, ID_OPEN as u32, 0);
        // Required so the menu closes when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let align = if GetSystemMetrics(SM_MENUDROPALIGNMENT) != 0 { TPM_RIGHTALIGN } else { TPM_LEFTALIGN };
        let r = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | align, x, y, None, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        r.0 as usize
    };
    match cmd {
        ID_OPEN => dispatch(TrayCommand::Open),
        ID_SETTINGS => dispatch(TrayCommand::Settings),
        ID_PAUSE => {
            // Optimistic flip; the app confirms with set_paused().
            with_state(|st| st.shared.paused.fetch_xor(true, Ordering::AcqRel));
            rebuild_icon();
            dispatch(TrayCommand::TogglePauseAutoLaunch);
        }
        ID_QUIT => dispatch(TrayCommand::Quit),
        _ => {}
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let taskbar_created = with_state(|st| st.taskbar_created).unwrap_or(0);
    match msg {
        WM_TRAY_ICON => {
            let event = (lparam.0 as u32) & 0xFFFF;
            match event {
                NIN_SELECT | NIN_KEYSELECT => dispatch(TrayCommand::Open),
                WM_CONTEXTMENU => {
                    let x = (wparam.0 & 0xFFFF) as u16 as i16 as i32;
                    let y = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                    show_menu(x, y);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_TRAY_PAUSED => {
            rebuild_icon();
            LRESULT(0)
        }
        WM_TRAY_TIP => {
            modify(true, false);
            LRESULT(0)
        }
        WM_TRAY_NOTIFY => {
            show_notes();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == RETRY_TIMER => {
            add_icon();
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            let p = PCWSTR(lparam.0 as *const u16);
            if !p.is_null() && unsafe { p.to_string() }.map(|s| s == "ImmersiveColorSet").unwrap_or(false) {
                rebuild_icon();
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_TRAY_EXIT | WM_CLOSE => {
            remove_icon();
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            remove_icon();
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        m if m != 0 && m == taskbar_created => {
            // Explorer restarted: the old icon is gone.
            with_state(|st| st.added = false);
            add_icon();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ---------------------------------------------------------------------------------------------
// Icon
// ---------------------------------------------------------------------------------------------

fn light_taskbar() -> bool {
    let mut v: u32 = 0;
    let mut n = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut v as *mut u32).cast()),
            Some(&mut n),
        )
    };
    r.is_ok() && v == 1
}

/// BGRA pixels (straight alpha) of the "0" ring: an upright ellipse outline, 4x4 supersampled.
pub fn ring_pixels(size: usize, rgb: (u8, u8, u8), alpha: f32) -> Vec<u32> {
    let s = size as f32;
    let (cx, cy) = (s / 2.0, s / 2.0);
    let (rx, ry) = (s * 0.34, s * 0.46);
    let t = (s * 0.15).max(1.6);
    let (irx, iry) = ((rx - t).max(0.5), (ry - t).max(0.5));
    let mut out = vec![0u32; size * size];
    const SS: usize = 4;
    for y in 0..size {
        for x in 0..size {
            let mut hit = 0u32;
            for sy in 0..SS {
                for sx in 0..SS {
                    let px = x as f32 + (sx as f32 + 0.5) / SS as f32 - cx;
                    let py = y as f32 + (sy as f32 + 0.5) / SS as f32 - cy;
                    let outer = (px / rx).powi(2) + (py / ry).powi(2) <= 1.0;
                    let inner = (px / irx).powi(2) + (py / iry).powi(2) < 1.0;
                    if outer && !inner {
                        hit += 1;
                    }
                }
            }
            let a = (hit as f32 / (SS * SS) as f32 * alpha * 255.0).round().clamp(0.0, 255.0) as u32;
            out[y * size + x] = (a << 24) | ((rgb.0 as u32) << 16) | ((rgb.1 as u32) << 8) | rgb.2 as u32;
        }
    }
    out
}

/// Returns (icon, owned). Falls back to the stock application icon if drawing fails.
fn make_icon(paused: bool) -> (HICON, bool) {
    unsafe {
        let size = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()).clamp(16, 64);
        let rgb = if light_taskbar() { (0x1C, 0x1C, 0x1C) } else { (0xFF, 0xFF, 0xFF) };
        let px = ring_pixels(size as usize, rgb, if paused { 0.45 } else { 1.0 });
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        if let Ok(color) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            if !bits.is_null() {
                std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, px.len());
                let row_bytes = (size as usize).div_ceil(16) * 2;
                let mask_bits = vec![0u8; row_bytes * size as usize];
                let mask = CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr().cast()));
                let ii = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
                let icon = CreateIconIndirect(&ii);
                let _ = DeleteObject(mask.into());
                let _ = DeleteObject(color.into());
                if let Ok(icon) = icon {
                    return (icon, true);
                }
            } else {
                let _ = DeleteObject(color.into());
            }
        }
        (LoadIconW(None, IDI_APPLICATION).unwrap_or_default(), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ring_is_hollow_and_opaque_on_the_stroke() {
        let s = 32;
        let px = ring_pixels(s, (255, 255, 255), 1.0);
        let alpha = |x: usize, y: usize| px[y * s + x] >> 24;
        assert_eq!(alpha(16, 16), 0, "centre must be transparent");
        assert_eq!(alpha(0, 0), 0, "corner must be transparent");
        // Left stroke around x = 16 - 0.34*32 + t/2 ~ 7.
        assert!(alpha(7, 16) > 200, "stroke should be opaque, got {}", alpha(7, 16));
    }
}
