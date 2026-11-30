//! Small Win32 helpers shared by the Windows modules.
use std::sync::OnceLock;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, CreateEventW, GetCurrentProcess, GetCurrentThread, GetProcessTimes, SetEvent, SetThreadPriority,
    THREAD_PRIORITY, WaitForSingleObject,
};
use windows::core::{HSTRING, PCWSTR};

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

/// A HANDLE that may be shared between threads (kernel handles are thread-agnostic).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SendHandle(pub HANDLE);
unsafe impl Send for SendHandle {}
unsafe impl Sync for SendHandle {}

/// Owned auto-reset (or manual-reset) Win32 event.
pub struct Event(HANDLE);
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    pub fn new_auto() -> Event {
        Event(unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.expect("CreateEventW"))
    }
    pub fn new_manual() -> Event {
        Event(unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.expect("CreateEventW"))
    }
    /// Named auto-reset event (single-instance IPC).
    pub fn new_named(name: &str) -> Option<Event> {
        unsafe { CreateEventW(None, false, false, &HSTRING::from(name)) }.ok().map(Event)
    }
    #[inline]
    pub fn set(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
    /// Wait up to `ms` (u32::MAX = infinite). Returns true if signaled.
    #[inline]
    pub fn wait(&self, ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
    pub fn handle(&self) -> HANDLE {
        self.0
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn qpc_freq() -> i64 {
    static F: OnceLock<i64> = OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f.max(1)
    })
}

/// Current QPC in 100 ns units (the time base of MFSampleExtension_DeviceReferenceSystemTime
/// and of MFGetSystemTime()).
#[inline]
pub fn qpc_100ns() -> u64 {
    let mut c = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
    }
    ((c as i128 * 10_000_000) / qpc_freq() as i128) as u64
}

fn ft_100ns(f: &FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

/// Total CPU time (user + kernel) consumed by this process, in ns.
pub fn process_cpu_ns() -> u64 {
    unsafe {
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        if GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u).is_ok() { (ft_100ns(&k) + ft_100ns(&u)) * 100 } else { 0 }
    }
}

/// Working set of this process in bytes.
pub fn working_set_bytes() -> u64 {
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb).is_ok() { pmc.WorkingSetSize as u64 } else { 0 }
    }
}

pub fn cpu_count() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

/// Raise the current thread: MMCSS task (e.g. "Capture", "Games") + Win32 priority.
/// Best effort, errors are ignored. The MMCSS handle is intentionally never reverted:
/// these threads live as long as the work they do.
pub fn boost_current_thread(mmcss_task: &str, priority: THREAD_PRIORITY) {
    unsafe {
        let mut idx = 0u32;
        let _ = AvSetMmThreadCharacteristicsW(&HSTRING::from(mmcss_task), &mut idx);
        let _ = SetThreadPriority(GetCurrentThread(), priority);
    }
}

/// `timeBeginPeriod(1)` for as long as the guard lives (1 ms waits/timeouts while the viewer is open).
pub struct TimerResolution;
impl TimerResolution {
    pub fn one_ms() -> TimerResolution {
        unsafe {
            windows::Win32::Media::timeBeginPeriod(1);
        }
        TimerResolution
    }
}
impl Drop for TimerResolution {
    fn drop(&mut self) {
        unsafe {
            windows::Win32::Media::timeEndPeriod(1);
        }
    }
}

/// Human readable text for an HRESULT error (message + hex code).
pub fn hr_text(e: &windows::core::Error) -> String {
    let m = e.message();
    let m = m.trim();
    if m.is_empty() { format!("0x{:08X}", e.code().0 as u32) } else { format!("{m} (0x{:08X})", e.code().0 as u32) }
}

/// Local wall-clock time as (year, month, day, hour, minute, second), without needing
/// extra windows-crate features: UTC from std + the local offset from FileTimeToLocalFileTime.
pub fn local_time() -> (i64, u32, u32, u32, u32, u32) {
    let utc = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    // FILETIME = 100 ns since 1601-01-01.
    let ft_utc = (utc + 11_644_473_600) as u64 * 10_000_000;
    let f = FILETIME { dwLowDateTime: ft_utc as u32, dwHighDateTime: (ft_utc >> 32) as u32 };
    let mut l = FILETIME::default();
    let local = unsafe {
        if windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime(&f, &mut l).is_ok() { (ft_100ns(&l) / 10_000_000) as i64 - 11_644_473_600 } else { utc }
    };
    let days = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400) as u32;
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d, secs / 3600, secs / 60 % 60, secs % 60)
}

/// System dark mode ("AppsUseLightTheme" == 0).
pub fn system_dark_mode() -> bool {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    let mut v: u32 = 1;
    let mut sz = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            &HSTRING::from("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut sz),
        )
    };
    r.is_ok() && v == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_time_is_sane() {
        let (y, m, d, h, mi, s) = local_time();
        assert!(y >= 2024 && (1..=12).contains(&m) && (1..=31).contains(&d) && h < 24 && mi < 60 && s < 60);
    }
    #[test]
    fn qpc_monotonic() {
        let a = qpc_100ns();
        let b = qpc_100ns();
        assert!(b >= a);
    }
}
