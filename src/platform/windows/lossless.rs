//! Lossless Scaling integration (optional, off by default). Only interacts with LS as a
//! normal installed program: detects install/running state, reads its configured hotkey
//! (read-only), sends that hotkey on "Scale now", shows a setup guide.
//! Never edits, patches or bundles LS. OWNER: Windows audio/system agent. STUB.
use crate::core::ui_model::LsStatus;

/// Install/running state. Cheap enough to call every few seconds (never faster).
pub fn status() -> LsStatus {
    LsStatus::NotInstalled
}

/// The scaling hotkey configured in LS (e.g. "Ctrl+Alt+S"), read from its Settings.xml.
pub fn configured_hotkey() -> Option<String> {
    None
}

/// Bring `hwnd` to the foreground and send the LS hotkey.
pub fn scale_now(_hwnd: isize, _hotkey: &str) -> Result<(), String> {
    Err("not implemented".into())
}

/// Markdown setup guide (exact LS settings per mode).
pub fn guide_markdown() -> &'static str {
    ""
}

/// Write the guide to the config dir and open it with the default app.
pub fn open_guide() -> Result<(), String> {
    Err("not implemented".into())
}
