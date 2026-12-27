//! tmog-core: metrics library over /proc, /sys and NVML.
//!
//! Every collector is a pure parser over text or a fixture directory tree,
//! unit-tested without root or a live procfs (mirrors the evildojo-tmog
//! design, in idiomatic Rust). Zero GUI dependencies by contract — the
//! rsTMOG bin (and any future TUI) consumes this crate.

pub mod actions;
pub mod cpu;
pub mod cpuinfo;
pub mod diskstats;
#[cfg(target_os = "linux")]
pub mod disktools;
#[cfg(target_os = "linux")]
pub mod drm_clients;
pub mod fs;
pub mod gpu;
pub mod hwmon;
pub mod linux;
pub mod loadavg;
#[cfg(target_os = "linux")]
pub mod memdump;
pub mod meminfo;
pub mod netdev;
pub mod platform;
pub mod pressure;
pub mod process;
pub mod process_table;
pub mod rapl;
pub mod ring;
pub mod settings;
pub mod sysinfo;
#[cfg(target_os = "windows")]
pub mod windows;
pub mod zfs;
