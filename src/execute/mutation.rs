//! Storage locks and atomic replacement for future shared-file edits.
//!
//! There are no provider write callers. The lock coordinates KLeaner instances only. A
//! caller must also preflight provider versions, homes and provider-specific locks.
#![allow(dead_code)]

#[cfg(target_os = "linux")]
#[path = "mutation/linux.rs"]
mod linux;
#[cfg(windows)]
#[path = "mutation/windows.rs"]
mod windows;
