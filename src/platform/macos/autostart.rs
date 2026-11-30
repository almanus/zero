//! Start at login.
//!
//! * macOS 13+, running from Zero.app: `SMAppService.mainAppService` (shows up in System
//!   Settings > General > Login Items). Such a login launch carries no arguments, so the app
//!   detects it from the launch Apple event (`keyAELaunchedAsLogInItem`) and behaves like
//!   `--background`.
//! * Otherwise (older macOS, unbundled binary, or SMAppService failure): a LaunchAgent plist
//!   in ~/Library/LaunchAgents that starts the executable with `--background`.
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::AnyClass;
use objc2_foundation::{NSAppleEventDescriptor, NSAppleEventManager, NSBundle, NSURL};
use objc2_service_management::{SMAppService, SMAppServiceStatus};
use std::path::PathBuf;

const LABEL: &str = "app.zero.viewer";
const KEY_AE_PROP_DATA: u32 = u32::from_be_bytes(*b"prdt");
const KEY_AE_LAUNCHED_AS_LOGIN_ITEM: u32 = u32::from_be_bytes(*b"lgit");

fn bundle_path() -> Option<String> {
    let p = NSBundle::mainBundle().bundlePath().to_string();
    if p.ends_with(".app") { Some(p) } else { None }
}

fn sm_available() -> bool {
    AnyClass::get(c"SMAppService").is_some() && bundle_path().is_some()
}

fn agent_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn write_agent() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let path = agent_path().ok_or("HOME not set")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>--background</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
        xml_escape(&exe.to_string_lossy())
    );
    std::fs::write(&path, body).map_err(|e| e.to_string())
}

fn remove_agent() {
    if let Some(p) = agent_path() {
        let _ = std::fs::remove_file(p);
    }
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    if sm_available() {
        // SAFETY: class presence checked above (macOS 13+).
        let svc = unsafe { SMAppService::mainAppService() };
        let res = if enabled {
            // SAFETY: plain method call.
            if unsafe { svc.status() } == SMAppServiceStatus::Enabled { Ok(()) } else { unsafe { svc.registerAndReturnError() } }
        } else {
            // SAFETY: plain method call.
            unsafe { svc.unregisterAndReturnError() }
        };
        match res {
            Ok(()) => {
                remove_agent();
                return Ok(());
            }
            Err(e) if !enabled => {
                // Not registered is fine when disabling.
                crate::zlog!("autostart: unregister: {}", e.localizedDescription());
                remove_agent();
                return Ok(());
            }
            Err(e) => crate::zlog!("autostart: SMAppService register failed ({}), using a LaunchAgent", e.localizedDescription()),
        }
    }
    if enabled {
        write_agent()
    } else {
        remove_agent();
        Ok(())
    }
}

pub fn is_enabled() -> bool {
    if sm_available() {
        // SAFETY: class presence checked.
        let st = unsafe { SMAppService::mainAppService().status() };
        if st == SMAppServiceStatus::Enabled || st == SMAppServiceStatus::RequiresApproval {
            return true;
        }
    }
    agent_path().map(|p| p.exists()).unwrap_or(false)
}

/// True when the system launched us as a login item (SMAppService main app service). Only
/// meaningful while the launch Apple event is being handled (applicationWill/DidFinishLaunching).
pub fn launched_as_login_item() -> bool {
    let Some(ev) = NSAppleEventManager::sharedAppleEventManager().currentAppleEvent() else { return false };
    // SAFETY: -[NSAppleEventDescriptor paramDescriptorForKeyword:(AEKeyword)] (binding needs CoreServices).
    let d: Option<Retained<NSAppleEventDescriptor>> = unsafe { msg_send![&*ev, paramDescriptorForKeyword: KEY_AE_PROP_DATA] };
    d.map(|d| d.enumCodeValue() == KEY_AE_LAUNCHED_AS_LOGIN_ITEM).unwrap_or(false)
}

/// Open System Settings > Login Items (macOS 13+), or reveal the LaunchAgent file.
pub fn open_login_items_settings() {
    if sm_available() {
        // SAFETY: class presence checked.
        unsafe { SMAppService::openSystemSettingsLoginItems() };
    } else if let Some(p) = agent_path().filter(|p| p.exists()) {
        let url = NSURL::fileURLWithPath(&objc2_foundation::NSString::from_str(&p.to_string_lossy()));
        objc2_app_kit::NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&objc2_foundation::NSArray::from_slice(&[&*url]));
    }
}
