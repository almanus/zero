//! Platform-independent core of Zero.
//!
//! Everything in here is pure Rust with no OS calls (except file IO for config/logs),
//! so it compiles identically on Windows and macOS and is unit-testable.
pub mod clock;
pub mod config;
pub mod controller;
pub mod hotkeys;
pub mod log;
pub mod mailbox;
pub mod modes;
pub mod signal;
pub mod stats;
pub mod ui_model;
