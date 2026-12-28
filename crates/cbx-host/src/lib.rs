#![forbid(unsafe_code)]
//! Single-process host runtime: storage, capture, hotkeys, tray, paste, sync, OCR, updates, and
//! the CLI one-shot operations.

pub mod cli;
pub mod cli_ops;
pub mod diagnose;
pub mod host;
pub mod launch;
pub mod logging;
#[cfg(feature = "perf-probe")]
pub mod perf_probe;
pub mod perf_trace;
pub mod platform_bundle;
pub mod resident;
pub mod resident_timers;
pub mod runtime;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
