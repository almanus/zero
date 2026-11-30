//! Lossless Scaling integration (optional, off by default). Only interacts with LS as a
//! normal installed program: detects install/running state, reads its configured hotkey
//! (read-only), sends that hotkey on "Scale now", shows a setup guide.
//! Never edits, patches or bundles LS, and never launches it. OWNER: Windows audio/system agent.
//!
//! LS has no public API or command line. Facts used here:
//! * Steam app 993090, installed as `<library>\steamapps\common\Lossless Scaling\LosslessScaling.exe`
//!   (libraries come from `HKCU\Software\Valve\Steam\SteamPath` + `steamapps\libraryfolders.vdf`).
//! * Settings: `%LOCALAPPDATA%\Lossless Scaling\Settings.xml`, top-level `<Hotkey>S</Hotkey>` and
//!   `<HotkeyModifierKeys>Alt Control</HotkeyModifierKeys>` (WPF key / modifier names).
//! * The hotkey is global, so sending it while Zero itself is the foreground window works even
//!   when LS runs elevated ("Start as admin"); injecting into an *elevated* foreground window
//!   would be blocked by UIPI, which is why `scale_now` focuses Zero first.
use crate::core::hotkeys::{Hotkey, Key, Mods};
use crate::core::ui_model::LsStatus;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC,
    MapVirtualKeyW, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindow, SW_RESTORE, SW_SHOWNORMAL, SetForegroundWindow, ShowWindow,
};
use windows::core::{HSTRING, PCWSTR, w};

/// Steam app id of Lossless Scaling.
pub const STEAM_APP_ID: u32 = 993090;
const EXE_NAME: &str = "LosslessScaling.exe";
const INSTALL_DIR_NAME: &str = "Lossless Scaling";
const CACHE_TTL: Duration = Duration::from_secs(3);

static STATUS_CACHE: Mutex<Option<(Instant, LsStatus)>> = Mutex::new(None);

/// Install/running state. Cheap enough to call every few seconds (never faster): the result
/// is cached and the process list / install folders are re-checked at most every 3 s.
pub fn status() -> LsStatus {
    if let Ok(g) = STATUS_CACHE.lock()
        && let Some((t, s)) = *g
            && t.elapsed() < CACHE_TTL {
                return s;
            }
    let s = if is_running() {
        LsStatus::Running
    } else if install_dir().is_some() {
        LsStatus::Installed
    } else {
        LsStatus::NotInstalled
    };
    if let Ok(mut g) = STATUS_CACHE.lock() {
        *g = Some((Instant::now(), s));
    }
    s
}

// ---------------------------------------------------------------------------------------------
// Install detection
// ---------------------------------------------------------------------------------------------

fn reg_string(root: HKEY, key: PCWSTR, value: PCWSTR) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    let mut bytes = (buf.len() * 2) as u32;
    let r = unsafe { RegGetValueW(root, key, value, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut bytes)) };
    if r.is_err() {
        return None;
    }
    let n = (bytes as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..n]).trim_end_matches('\0').to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Steam's install folder (HKCU SteamPath, else the HKLM InstallPath).
pub fn steam_dir() -> Option<PathBuf> {
    reg_string(HKEY_CURRENT_USER, w!("Software\\Valve\\Steam"), w!("SteamPath"))
        .or_else(|| reg_string(HKEY_LOCAL_MACHINE, w!("SOFTWARE\\WOW6432Node\\Valve\\Steam"), w!("InstallPath")))
        .or_else(|| reg_string(HKEY_LOCAL_MACHINE, w!("SOFTWARE\\Valve\\Steam"), w!("InstallPath")))
        .map(|s| PathBuf::from(s.replace('/', "\\")))
}

/// All `"path"` values of a libraryfolders.vdf (VDF strings escape backslashes as `\\`).
fn vdf_library_paths(vdf: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in vdf.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("\"path\"") else { continue };
        let rest = rest.trim();
        let Some(inner) = rest.strip_prefix('"') else { continue };
        let Some(end) = inner.rfind('"') else { continue };
        let p = inner[..end].replace("\\\\", "\\");
        if !p.is_empty() {
            out.push(PathBuf::from(p));
        }
    }
    out
}

/// Every Steam library folder (Steam's own folder first).
pub fn steam_libraries() -> Vec<PathBuf> {
    let mut libs = Vec::new();
    if let Some(steam) = steam_dir() {
        if let Ok(vdf) = std::fs::read_to_string(steam.join("steamapps").join("libraryfolders.vdf")) {
            libs.extend(vdf_library_paths(&vdf));
        }
        libs.insert(0, steam);
    }
    let mut seen: Vec<String> = Vec::new();
    libs.retain(|p| {
        let k = p.to_string_lossy().to_lowercase().trim_end_matches('\\').to_string();
        if seen.contains(&k) {
            false
        } else {
            seen.push(k);
            true
        }
    });
    libs
}

/// LS install folder (the one containing LosslessScaling.exe), if installed through Steam.
pub fn install_dir() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = steam_libraries().into_iter().map(|l| l.join("steamapps").join("common").join(INSTALL_DIR_NAME)).collect();
    // Last resort: the default Steam location even if the registry is missing.
    candidates.push(PathBuf::from(r"C:\Program Files (x86)\Steam\steamapps\common").join(INSTALL_DIR_NAME));
    candidates.into_iter().find(|d| d.join(EXE_NAME).is_file())
}

/// True when a LosslessScaling.exe process exists (any session/elevation; names only).
pub fn is_running() -> bool {
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut pe = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = false;
        let mut ok = Process32FirstW(snap, &mut pe).is_ok();
        while ok {
            let len = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
            if String::from_utf16_lossy(&pe.szExeFile[..len]).eq_ignore_ascii_case(EXE_NAME) {
                found = true;
                break;
            }
            ok = Process32NextW(snap, &mut pe).is_ok();
        }
        let _ = CloseHandle(snap);
        found
    }
}

// ---------------------------------------------------------------------------------------------
// Hotkey from LS's own settings (read-only)
// ---------------------------------------------------------------------------------------------

/// `%LOCALAPPDATA%\Lossless Scaling\Settings.xml`.
pub fn settings_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join(INSTALL_DIR_NAME).join("Settings.xml"))
}

/// The scaling hotkey configured in LS (e.g. "Ctrl+Alt+S"), read from its Settings.xml.
/// Returns None when the file is missing or the key is one Zero's hotkey syntax cannot express
/// (the returned string always parses with `core::hotkeys::Hotkey::parse`).
pub fn configured_hotkey() -> Option<String> {
    let xml = std::fs::read_to_string(settings_path()?).ok()?;
    parse_ls_hotkey(&xml)
}

fn xml_text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    Some(xml[start..end].trim())
}

/// WPF `Key` / WinForms `Keys` name -> Zero hotkey key name.
fn ls_key_name(k: &str) -> Option<String> {
    let l = k.trim().to_ascii_lowercase();
    let named = match l.as_str() {
        "space" => "Space",
        "enter" | "return" => "Enter",
        "tab" => "Tab",
        "back" | "backspace" => "Backspace",
        "delete" => "Delete",
        "insert" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pageup" | "prior" => "PageUp",
        "pagedown" | "next" => "PageDown",
        "left" => "Left",
        "right" => "Right",
        "up" => "Up",
        "down" => "Down",
        "escape" => "Escape",
        "pause" => "Pause",
        "printscreen" | "snapshot" => "PrintScreen",
        "oemcomma" => "Comma",
        "oemperiod" => "Period",
        "oemminus" => "Minus",
        "oemplus" => "Equals",
        _ => "",
    };
    if !named.is_empty() {
        return Some(named.to_string());
    }
    let u = k.trim().to_ascii_uppercase();
    if u.len() == 1 && u.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Some(u);
    }
    if u.len() == 2 && u.starts_with('D') && u.as_bytes()[1].is_ascii_digit() {
        return Some(u[1..].to_string());
    }
    if let Some(n) = u.strip_prefix('F').and_then(|n| n.parse::<u8>().ok())
        && (1..=24).contains(&n) {
            return Some(format!("F{n}"));
        }
    None
}

/// Parse LS's `<Hotkey>` + `<HotkeyModifierKeys>` into Zero's "Ctrl+Alt+S" form.
pub fn parse_ls_hotkey(xml: &str) -> Option<String> {
    // Only look before the profile list: the global hotkey is a top-level element.
    let head = match xml.find("<GameProfiles") {
        Some(i) => &xml[..i],
        None => xml,
    };
    let key = ls_key_name(xml_text(head, "Hotkey")?)?;
    let mods = xml_text(head, "HotkeyModifierKeys").unwrap_or("");
    let (mut ctrl, mut alt, mut shift, mut win) = (false, false, false, false);
    for m in mods.split(|c: char| c.is_whitespace() || c == ',').filter(|s| !s.is_empty()) {
        match m.to_ascii_lowercase().as_str() {
            "control" | "ctrl" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "windows" | "win" => win = true,
            "none" => {}
            _ => return None,
        }
    }
    let mut s = String::new();
    for (on, name) in [(ctrl, "Ctrl+"), (alt, "Alt+"), (shift, "Shift+"), (win, "Win+")] {
        if on {
            s.push_str(name);
        }
    }
    s.push_str(&key);
    Hotkey::parse(&s).map(|_| s)
}

// ---------------------------------------------------------------------------------------------
// Scale now: focus Zero, send the chord
// ---------------------------------------------------------------------------------------------

const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_LWIN: u16 = 0x5B;
const VK_RWIN: u16 = 0x5C;
const VK_LSHIFT: u16 = 0xA0;
const VK_RSHIFT: u16 = 0xA1;
const VK_LCONTROL: u16 = 0xA2;
const VK_RCONTROL: u16 = 0xA3;
const VK_LMENU: u16 = 0xA4;
const VK_RMENU: u16 = 0xA5;

/// Win32 virtual-key code for a Zero hotkey key.
pub fn vk_for(key: Key) -> u16 {
    match key {
        Key::Char(c) => c.to_ascii_uppercase() as u16,
        Key::F(n) => 0x70 + (n.clamp(1, 24) as u16 - 1),
        Key::Escape => 0x1B,
        Key::Space => 0x20,
        Key::Enter => 0x0D,
        Key::Tab => 0x09,
        Key::Backspace => 0x08,
        Key::Delete => 0x2E,
        Key::Insert => 0x2D,
        Key::Home => 0x24,
        Key::End => 0x23,
        Key::PageUp => 0x21,
        Key::PageDown => 0x22,
        Key::Left => 0x25,
        Key::Up => 0x26,
        Key::Right => 0x27,
        Key::Down => 0x28,
        Key::PrintScreen => 0x2C,
        Key::Pause => 0x13,
        Key::Comma => 0xBC,
        Key::Period => 0xBE,
        Key::Minus => 0xBD,
        Key::Equals => 0xBB,
    }
}

fn is_extended(vk: u16) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2D | 0x2E | 0x2C | VK_LWIN | VK_RWIN | VK_RCONTROL | VK_RMENU)
}

fn key_input(vk: u16, up: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    if is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

fn chord_mod_vks(m: &Mods) -> Vec<u16> {
    let mut v = Vec::new();
    if m.ctrl {
        v.push(VK_CONTROL);
    }
    if m.alt {
        v.push(VK_MENU);
    }
    if m.shift {
        v.push(VK_SHIFT);
    }
    if m.meta {
        v.push(VK_LWIN);
    }
    v
}

fn key_down_now(vk: u16) -> bool {
    (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0
}

/// Modifiers that are held but not part of the chord (e.g. Shift still down from the
/// Ctrl+Shift+L that triggered "Scale now") would turn Ctrl+Alt+S into Ctrl+Alt+Shift+S and
/// LS would ignore it. Wait briefly for the user to let go, then release them synthetically.
fn release_stray_modifiers(m: &Mods) {
    let stray: Vec<u16> = [
        (m.shift, [VK_LSHIFT, VK_RSHIFT]),
        (m.ctrl, [VK_LCONTROL, VK_RCONTROL]),
        (m.alt, [VK_LMENU, VK_RMENU]),
        (m.meta, [VK_LWIN, VK_RWIN]),
    ]
    .iter()
    .filter(|(wanted, _)| !*wanted)
    .flat_map(|(_, vks)| vks.iter().copied())
    .collect();
    let deadline = Instant::now() + Duration::from_millis(300);
    while stray.iter().any(|&vk| key_down_now(vk)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let ups: Vec<INPUT> = stray.iter().filter(|&&vk| key_down_now(vk)).map(|&vk| key_input(vk, true)).collect();
    if !ups.is_empty() {
        unsafe { SendInput(&ups, std::mem::size_of::<INPUT>() as i32) };
    }
}

/// Bring `hwnd` to the foreground. Plain SetForegroundWindow works when this process owns the
/// foreground already (the usual case: the user clicked Zero or pressed Zero's hotkey);
/// otherwise attach to the foreground thread's input queue, which lets the call through.
pub fn bring_to_foreground(hwnd: isize) -> Result<(), String> {
    let h = HWND(hwnd as *mut core::ffi::c_void);
    unsafe {
        if !IsWindow(Some(h)).as_bool() {
            return Err("Zero's window handle is not valid".into());
        }
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        if GetForegroundWindow() != h && !SetForegroundWindow(h).as_bool() {
            let fg = GetForegroundWindow();
            let fg_tid = if fg.is_invalid() { 0 } else { GetWindowThreadProcessId(fg, None) };
            let me = GetCurrentThreadId();
            let attached = fg_tid != 0 && fg_tid != me && windows::Win32::System::Threading::AttachThreadInput(me, fg_tid, true).as_bool();
            let _ = BringWindowToTop(h);
            let _ = SetForegroundWindow(h);
            if attached {
                let _ = windows::Win32::System::Threading::AttachThreadInput(me, fg_tid, false);
            }
        }
        let deadline = Instant::now() + Duration::from_millis(200);
        while GetForegroundWindow() != h {
            if Instant::now() >= deadline {
                return Err("Windows did not let Zero come to the front, so the Lossless Scaling hotkey was not sent. \
                            Click Zero once and try again (or press the LS hotkey yourself)."
                    .into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

/// Send `hotkey` (Zero syntax, e.g. "Ctrl+Alt+S") as one chord: modifiers down, key down/up,
/// modifiers up. Errors if Windows rejected the injected input.
pub fn send_chord(hotkey: &str) -> Result<(), String> {
    let hk = Hotkey::parse(hotkey).ok_or_else(|| format!("\"{hotkey}\" is not a valid hotkey (example: Ctrl+Alt+S)"))?;
    release_stray_modifiers(&hk.mods);
    let mods = chord_mod_vks(&hk.mods);
    let vk = vk_for(hk.key);
    let mut inputs: Vec<INPUT> = Vec::with_capacity(mods.len() * 2 + 2);
    inputs.extend(mods.iter().map(|&m| key_input(m, false)));
    inputs.push(key_input(vk, false));
    inputs.push(key_input(vk, true));
    inputs.extend(mods.iter().rev().map(|&m| key_input(m, true)));
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        let err = windows::core::Error::from_thread();
        // Make sure no modifier stays logically stuck after a partial injection.
        let ups: Vec<INPUT> = mods.iter().map(|&m| key_input(m, true)).collect();
        unsafe { SendInput(&ups, std::mem::size_of::<INPUT>() as i32) };
        return Err(format!(
            "Windows blocked the simulated {hotkey} ({sent}/{} key events sent: {}). This happens when an \
             administrator window has focus (UIPI). Click Zero and try again, or press the hotkey yourself.",
            inputs.len(),
            err.message()
        ));
    }
    Ok(())
}

/// Bring `hwnd` to the foreground and send the LS hotkey.
///
/// Blocks for at most ~0.5 s (waiting for the window to come forward and for stray modifier
/// keys from the triggering shortcut to be released). Does not check whether LS is running;
/// callers may show `status()` alongside.
pub fn scale_now(hwnd: isize, hotkey: &str) -> Result<(), String> {
    // Validate before touching focus.
    Hotkey::parse(hotkey).ok_or_else(|| format!("\"{hotkey}\" is not a valid hotkey (example: Ctrl+Alt+S)"))?;
    bring_to_foreground(hwnd)?;
    send_chord(hotkey)?;
    crate::zlog!("lossless: sent {hotkey} to scale Zero");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Guide
// ---------------------------------------------------------------------------------------------

/// Markdown setup guide (exact LS settings per mode). Same text as docs/LOSSLESS.md.
pub fn guide_markdown() -> &'static str {
    include_str!("../../../docs/LOSSLESS.md")
}

/// Write the guide to `<config dir>\LOSSLESS-SETUP.md` (only rewritten when it changed).
pub fn write_guide() -> Result<PathBuf, String> {
    let dir = crate::core::config::config_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let path = dir.join("LOSSLESS-SETUP.md");
    let body = guide_markdown();
    if std::fs::read_to_string(&path).map(|s| s != body).unwrap_or(true) {
        std::fs::write(&path, body).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    }
    Ok(path)
}

fn shell_open(path: &Path) -> Result<(), String> {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::ShellExecuteW;
    let file = HSTRING::from(path.as_os_str());
    unsafe {
        // ShellExecute wants an STA; this runs on a short-lived helper thread (see open_guide).
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
        let mut r = ShellExecuteW(None, w!("open"), &file, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL).0 as isize;
        if r <= 32 {
            // No app registered for .md: fall back to Notepad.
            let args = HSTRING::from(format!("\"{}\"", path.display()));
            r = ShellExecuteW(None, w!("open"), w!("notepad.exe"), &args, PCWSTR::null(), SW_SHOWNORMAL).0 as isize;
        }
        if com {
            CoUninitialize();
        }
        if r <= 32 { Err(format!("could not open {} (ShellExecute error {r})", path.display())) } else { Ok(()) }
    }
}

/// Write the guide to the config dir and open it with the default app.
pub fn open_guide() -> Result<(), String> {
    let path = write_guide()?;
    std::thread::spawn(move || shell_open(&path)).join().map_err(|_| "guide opener thread failed".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ls_settings_hotkey() {
        let xml = "<Settings>\n  <Hotkey>S</Hotkey>\n  <HotkeyModifierKeys>Alt Control</HotkeyModifierKeys>\n  <GameProfiles><Profile><Hotkey>Q</Hotkey></Profile></GameProfiles></Settings>";
        assert_eq!(parse_ls_hotkey(xml).as_deref(), Some("Ctrl+Alt+S"));
        let xml = "<Hotkey>D5</Hotkey><HotkeyModifierKeys>Shift, Windows</HotkeyModifierKeys>";
        assert_eq!(parse_ls_hotkey(xml).as_deref(), Some("Shift+Win+5"));
        let xml = "<Hotkey>F10</Hotkey><HotkeyModifierKeys>None</HotkeyModifierKeys>";
        assert_eq!(parse_ls_hotkey(xml).as_deref(), Some("F10"));
        assert_eq!(parse_ls_hotkey("<Hotkey>OemComma</Hotkey><HotkeyModifierKeys>Control</HotkeyModifierKeys>").as_deref(), Some("Ctrl+Comma"));
        assert_eq!(parse_ls_hotkey("<Hotkey>NumPad1</Hotkey>"), None);
        assert_eq!(parse_ls_hotkey("<Settings/>"), None);
    }

    #[test]
    fn vdf_paths() {
        let vdf = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"C:\\\\Program Files (x86)\\\\Steam\"\n\t}\n\t\"1\"\n\t{\n\t\t\"path\"\t\t\"D:\\\\SteamLibrary\"\n\t}\n}";
        let p = vdf_library_paths(vdf);
        assert_eq!(p, vec![PathBuf::from(r"C:\Program Files (x86)\Steam"), PathBuf::from(r"D:\SteamLibrary")]);
    }

    #[test]
    fn vk_codes() {
        assert_eq!(vk_for(Key::Char('s')), 0x53);
        assert_eq!(vk_for(Key::F(1)), 0x70);
        assert_eq!(vk_for(Key::F(24)), 0x87);
        assert_eq!(vk_for(Key::Char('5')), 0x35);
    }

    #[test]
    fn guide_has_key_facts() {
        let g = guide_markdown();
        for needle in ["Zero.exe", "Auto Scale", "DXGI", "allow tearing", "Max frame latency", "Queue target", "LSFG 3", "Ctrl+Alt+S", "ls_hotkey", "Multi Display Mode"] {
            assert!(g.contains(needle), "guide misses {needle}");
        }
    }
}
