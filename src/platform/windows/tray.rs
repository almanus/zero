//! Notification-area (tray) icon with menu: Open, Settings, Pause auto-launch, Quit.
//! Runs on its own thread with its own hidden window; commands are delivered through the
//! callback. OWNER: Windows audio/system agent. STUB.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    Open,
    Settings,
    TogglePauseAutoLaunch,
    Quit,
}

pub struct Tray {}

impl Tray {
    /// Create the tray icon. `on_command` is called on the tray thread.
    pub fn spawn(_on_command: Box<dyn Fn(TrayCommand) + Send + Sync>) -> Result<Tray, String> {
        Ok(Tray {})
    }
    /// Update the check mark of "Pause auto-launch".
    pub fn set_paused(&self, _paused: bool) {}
    /// Tooltip, e.g. "Zero - watching for signal".
    pub fn set_tooltip(&self, _text: &str) {}
    /// Show a balloon/toast notification (optional, best effort).
    pub fn notify(&self, _title: &str, _body: &str) {}
}
