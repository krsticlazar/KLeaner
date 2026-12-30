//! Storage locks and guarded mutation primitives. The lock coordinates KLeaner instances.
//! Writers also verify the provider, the scope, and the reviewed storage.
#[cfg(target_os = "linux")]
#[path = "mutation/linux.rs"]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

#[cfg(windows)]
#[cfg_attr(not(test), allow(dead_code))]
#[path = "mutation/windows.rs"]
mod windows;
#[cfg(windows)]
pub(super) use windows::StorageLock;
