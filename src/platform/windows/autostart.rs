//! Start-at-login via HKCU\Software\Microsoft\Windows\CurrentVersion\Run ("Zero" =
//! "<exe>" --background). OWNER: Windows audio/system agent.
//!
//! Only the current user's Run key is touched (no admin rights, no scheduled task).
//! Task Manager's "Startup apps" page can disable the entry independently; that choice lives
//! in `...\Explorer\StartupApproved\Run`. `is_enabled()` honours it, and an explicit
//! `set_enabled(true)` from Zero's own settings clears Zero's (and only Zero's) disable flag.
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::{PCWSTR, w};

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const APPROVED_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");
const VALUE_NAME: PCWSTR = w!("Zero");

fn win32_err(what: &str, e: WIN32_ERROR) -> String {
    format!("{what}: {}", windows::core::Error::from_hresult(e.to_hresult()).message())
}

/// The exact command line Zero registers: `"<current exe>" --background`.
pub fn command_line() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;
    Ok(format!("\"{}\" --background", exe.display()))
}

/// The raw Run value currently registered for Zero, if any.
pub fn registered_command() -> Option<String> {
    let mut buf = vec![0u16; 2048];
    let mut bytes = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE_NAME, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut bytes))
    };
    if r != ERROR_SUCCESS {
        return None;
    }
    let n = (bytes as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..n]);
    Some(s.trim_end_matches('\0').to_string())
}

/// Executable path part of a Run command line (quoted or bare).
fn exe_of(cmd: &str) -> &str {
    let c = cmd.trim();
    if let Some(rest) = c.strip_prefix('"') {
        return rest.split('"').next().unwrap_or("");
    }
    // Unquoted: everything up to " --" (paths with spaces are always quoted by us).
    match c.find(" --") {
        Some(i) => &c[..i],
        None => c,
    }
}

fn same_path(a: &str, b: &std::path::Path) -> bool {
    let norm = |s: &str| s.replace('/', "\\").trim_start_matches("\\\\?\\").to_lowercase();
    if norm(a) == norm(&b.to_string_lossy()) {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// True when Task Manager's "Startup apps" page has Zero switched off.
pub fn disabled_in_task_manager() -> bool {
    let mut data = [0u8; 16];
    let mut bytes = data.len() as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, APPROVED_KEY, VALUE_NAME, RRF_RT_REG_BINARY, None, Some(data.as_mut_ptr().cast()), Some(&mut bytes))
    };
    // First byte: 0x02/0x06 = enabled, 0x03/0x07 = disabled (odd = disabled). Missing = enabled.
    r == ERROR_SUCCESS && bytes >= 1 && data[0] & 1 == 1
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    if enabled {
        let cmd = command_line()?;
        let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
        let r = unsafe {
            RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE_NAME, REG_SZ.0, Some(wide.as_ptr().cast()), (wide.len() * 2) as u32)
        };
        if r != ERROR_SUCCESS {
            return Err(win32_err("could not write the Run key", r));
        }
        if disabled_in_task_manager() {
            // The user just asked for start-at-login inside Zero: drop Zero's own "disabled" mark.
            let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, APPROVED_KEY, VALUE_NAME) };
        }
        crate::zlog!("autostart: enabled ({cmd})");
    } else {
        let r = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE_NAME) };
        if r != ERROR_SUCCESS && r != ERROR_FILE_NOT_FOUND {
            return Err(win32_err("could not remove the Run key", r));
        }
        crate::zlog!("autostart: disabled");
    }
    Ok(())
}

/// True when the Run value exists, points at the currently running exe and is not switched
/// off in Task Manager.
pub fn is_enabled() -> bool {
    let Some(cmd) = registered_command() else { return false };
    let Ok(exe) = std::env::current_exe() else { return false };
    same_path(exe_of(&cmd), &exe) && !disabled_in_task_manager()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_exe_from_command() {
        assert_eq!(exe_of("\"C:\\Program Files\\Zero\\Zero.exe\" --background"), "C:\\Program Files\\Zero\\Zero.exe");
        assert_eq!(exe_of("C:\\Zero\\Zero.exe --background"), "C:\\Zero\\Zero.exe");
        assert_eq!(exe_of("C:\\Zero\\Zero.exe"), "C:\\Zero\\Zero.exe");
        assert!(same_path("c:/zero/zero.exe", std::path::Path::new("C:\\Zero\\Zero.exe")));
    }
}
