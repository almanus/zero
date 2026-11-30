//! Small Win32 helpers shared by the Windows modules.
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};

/// Re-attach stdout/stderr to the parent console (release builds are GUI subsystem).
pub fn attach_console() {
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// RAII COM initialisation for the current thread.
pub struct ComGuard(bool);
impl ComGuard {
    pub fn init_mta() -> ComGuard {
        let ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        ComGuard(ok)
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}
