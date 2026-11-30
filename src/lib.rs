//! Zero: ultra-low-latency capture card viewer.
//!
//! * `core`     - platform-independent logic (mailbox, config, modes, stats, signal detection, UI model).
//! * `platform` - per-OS capture / render / audio / window / tray, behind the interfaces in `platform::mod`.
pub mod core;
pub mod platform;
