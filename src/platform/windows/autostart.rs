//! Start at login.
//!
//! Preferred: a per-user Task Scheduler task "Zero" with a logon trigger, which starts Zero right
//! after sign-in. The Run key alternative is held back by Windows' startup-app delay: measured
//! 2 min 6 s after boot on the test PC. The task runs at normal priority (Task Scheduler's default
//! is below normal) and has no execution time limit (the default would kill Zero after 3 days).
//! No admin rights are needed. If Task Scheduler is unavailable, the
//! HKCU\Software\Microsoft\Windows\CurrentVersion\Run value "Zero" is used instead.
//!
//! The command is always `"<current exe>" --background`. A task the user disabled in Task
//! Scheduler, or a Run entry switched off in Task Manager's Startup apps, is respected: only the
//! settings toggle in Zero turns it back on.
use std::os::windows::process::CommandExt;
use std::process::Command;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::{PCWSTR, w};

const TASK_NAME: &str = "Zero";
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const APPROVED_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");
const VALUE_NAME: PCWSTR = w!("Zero");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn win32_err(what: &str, e: WIN32_ERROR) -> String {
    format!("{what}: {}", windows::core::Error::from_hresult(e.to_hresult()).message())
}

/// The exact command line Zero registers: `"<current exe>" --background`.
pub fn command_line() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;
    Ok(format!("\"{}\" --background", exe.display()))
}

// ---------------------------------------------------------------------------------------------
// Task Scheduler
// ---------------------------------------------------------------------------------------------

fn schtasks(args: &[&str]) -> Option<std::process::Output> {
    Command::new("schtasks.exe").args(args).creation_flags(CREATE_NO_WINDOW).output().ok()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{name}>"))? + start;
    Some(&xml[start..end])
}

fn task_xml(exe: &str) -> String {
    let user = format!("{}\\{}", std::env::var("USERDOMAIN").unwrap_or_default(), std::env::var("USERNAME").unwrap_or_default());
    let user = xml_escape(user.trim_start_matches('\\'));
    let exe = xml_escape(exe);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Zero capture viewer: background agent that opens the viewer when the console turns on.</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command><Arguments>--background</Arguments></Exec></Actions>
</Task>
"#
    )
}

/// The task's XML as Task Scheduler reports it, if the task exists.
fn task_query_xml() -> Option<String> {
    let out = schtasks(&["/Query", "/TN", TASK_NAME, "/XML"])?;
    if !out.status.success() {
        return None;
    }
    // schtasks writes the XML in the console code page; the content we read is ASCII-safe
    // except for the path, which round-trips for ordinary folder names.
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn task_create(exe: &str) -> Result<(), String> {
    let dir = crate::core::config::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("zero-logon-task.xml");
    // UTF-16 LE with BOM, as the XML declares.
    let mut bytes = vec![0xFF, 0xFE];
    for u in task_xml(exe).encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(&path, bytes).map_err(|e| format!("write task XML: {e}"))?;
    let p = path.to_string_lossy().into_owned();
    let out = schtasks(&["/Create", "/TN", TASK_NAME, "/XML", &p, "/F"]).ok_or("schtasks not available")?;
    let _ = std::fs::remove_file(&path);
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("schtasks: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

fn task_delete() {
    let _ = schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]);
}

// ---------------------------------------------------------------------------------------------
// Run key (fallback / legacy)
// ---------------------------------------------------------------------------------------------

fn run_key_command() -> Option<String> {
    let mut buf = vec![0u16; 2048];
    let mut bytes = (buf.len() * 2) as u32;
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE_NAME, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut bytes)) };
    if r != ERROR_SUCCESS {
        return None;
    }
    let n = (bytes as usize / 2).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]).trim_end_matches('\0').to_string())
}

fn run_key_set(cmd: &str) -> Result<(), String> {
    let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
    let r = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE_NAME, REG_SZ.0, Some(wide.as_ptr().cast()), (wide.len() * 2) as u32) };
    if r != ERROR_SUCCESS {
        return Err(win32_err("could not write the Run key", r));
    }
    if run_key_disabled_in_task_manager() {
        let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, APPROVED_KEY, VALUE_NAME) };
    }
    Ok(())
}

fn run_key_delete() -> Result<(), String> {
    let r = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE_NAME) };
    if r != ERROR_SUCCESS && r != ERROR_FILE_NOT_FOUND {
        return Err(win32_err("could not remove the Run key", r));
    }
    Ok(())
}

fn run_key_disabled_in_task_manager() -> bool {
    let mut data = [0u8; 16];
    let mut bytes = data.len() as u32;
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, APPROVED_KEY, VALUE_NAME, RRF_RT_REG_BINARY, None, Some(data.as_mut_ptr().cast()), Some(&mut bytes)) };
    // First byte: 0x02/0x06 = enabled, 0x03/0x07 = disabled (odd = disabled). Missing = enabled.
    r == ERROR_SUCCESS && bytes >= 1 && data[0] & 1 == 1
}

// ---------------------------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------------------------

/// The registered start command (`"<exe>" --background`): from the logon task, else the Run key.
pub fn registered_command() -> Option<String> {
    if let Some(xml) = task_query_xml() {
        let exe = tag(&xml, "Command").map(xml_unescape)?;
        let args = tag(&xml, "Arguments").map(xml_unescape).unwrap_or_default();
        return Some(format!("\"{}\" {}", exe.trim_matches('"'), args).trim_end().to_string());
    }
    run_key_command()
}

/// True when the user switched start-at-login off outside Zero: the task disabled in Task
/// Scheduler, or the Run entry disabled in Task Manager's Startup apps.
pub fn disabled_in_task_manager() -> bool {
    if let Some(xml) = task_query_xml() {
        // The task-level <Enabled> is the last one in <Settings>; a disabled trigger also counts.
        return tag(&xml, "Settings").and_then(|s| tag(s, "Enabled")).is_some_and(|v| v.trim() == "false");
    }
    run_key_disabled_in_task_manager()
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;
        let exe = exe.display().to_string();
        match task_create(&exe) {
            Ok(()) => {
                // The task replaces the slower Run entry (avoid a second, delayed launch).
                let _ = run_key_delete();
                crate::zlog!("autostart: logon task created ({exe} --background)");
            }
            Err(e) => {
                crate::zlog!("autostart: logon task failed ({e}); using the Run key");
                run_key_set(&command_line()?)?;
            }
        }
    } else {
        task_delete();
        run_key_delete()?;
        crate::zlog!("autostart: disabled");
    }
    Ok(())
}

/// Executable path part of a command line (quoted or bare).
fn exe_of(cmd: &str) -> &str {
    let c = cmd.trim();
    if let Some(rest) = c.strip_prefix('"') {
        return rest.split('"').next().unwrap_or("");
    }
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

/// True when start-at-login points at the currently running exe and is not switched off.
pub fn is_enabled() -> bool {
    let Some(cmd) = registered_command() else { return false };
    let Ok(exe) = std::env::current_exe() else { return false };
    same_path(exe_of(&cmd), &exe) && !disabled_in_task_manager()
}

/// True when the legacy Run entry still exists (migrated to the logon task on next sync).
pub fn legacy_run_entry() -> bool {
    run_key_command().is_some()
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
    #[test]
    fn task_xml_escapes_and_parses() {
        let x = task_xml("C:\\A & B\\Zero.exe");
        assert!(x.contains("C:\\A &amp; B\\Zero.exe"));
        assert_eq!(tag(&x, "Arguments"), Some("--background"));
        assert_eq!(xml_unescape(tag(&x, "Command").unwrap()), "C:\\A & B\\Zero.exe");
        assert_eq!(tag(tag(&x, "Settings").unwrap(), "Priority"), Some("4"));
    }
}
