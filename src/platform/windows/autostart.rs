//! Start-at-login via HKCU\Software\Microsoft\Windows\CurrentVersion\Run ("Zero" =
//! "<exe>" --background). OWNER: Windows audio/system agent. STUB.

pub fn set_enabled(_enabled: bool) -> Result<(), String> {
    Ok(())
}

pub fn is_enabled() -> bool {
    false
}
