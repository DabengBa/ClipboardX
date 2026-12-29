//! Feature-gated cross-process persistence boundary synchronization primitives.
//!
//! When compiled without the `fault-injection` feature (including all default and release builds),
//! [`FAULT_INJECTION_ENABLED`] is `false` and [`notify_and_park_if_armed`] compiles to an empty
//! inline no-op with zero runtime cost and zero environment inspection.
//!
//! When compiled with `--features fault-injection`, a test harness may arm one persistence
//! boundary via environment variables so a child process publishes a ready marker containing its
//! run identifier, stage, PID, and boundary metadata, then parks indefinitely before crossing
//! that boundary until the parent process confirms arrival and terminates the child externally.

/// Environment variable selecting the single persistence boundary stage to arm.
pub const ENV_FAULT_STAGE: &str = "CBX_FAULT_POINT_STAGE";
/// Environment variable pointing to the ready-marker file created when the boundary is reached.
pub const ENV_FAULT_READY_FILE: &str = "CBX_FAULT_POINT_READY_FILE";
/// Environment variable carrying the unique parent-assigned run identifier for correlation.
pub const ENV_FAULT_RUN_ID: &str = "CBX_FAULT_POINT_RUN_ID";
/// Optional substring filter matched against the boundary detail string before arming triggers.
pub const ENV_FAULT_FILTER: &str = "CBX_FAULT_POINT_FILTER";

/// Compile-time indicator of whether cross-process fault boundary hooks are enabled in this build.
#[cfg(feature = "fault-injection")]
pub const FAULT_INJECTION_ENABLED: bool = true;

/// Compile-time indicator of whether cross-process fault boundary hooks are enabled in this build.
#[cfg(not(feature = "fault-injection"))]
pub const FAULT_INJECTION_ENABLED: bool = false;

/// Checks whether the current build and environment have armed `stage` (and optional detail
/// filter). When matched, writes a correlation marker atomically via direct filesystem primitives
/// and parks the current thread permanently so the parent process can externally terminate the
/// child before execution crosses the persistence boundary.
#[cfg(feature = "fault-injection")]
pub fn notify_and_park_if_armed(stage: &str, detail: &str) {
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::PathBuf;

    let Ok(armed_stage) = std::env::var(ENV_FAULT_STAGE) else {
        return;
    };
    if armed_stage != stage {
        return;
    }
    if let Ok(filter) = std::env::var(ENV_FAULT_FILTER)
        && !filter.is_empty()
        && !detail.contains(filter.as_str())
    {
        return;
    }
    let Ok(ready_path_raw) = std::env::var(ENV_FAULT_READY_FILE) else {
        return;
    };
    if ready_path_raw.is_empty() {
        return;
    }
    let run_id = std::env::var(ENV_FAULT_RUN_ID).unwrap_or_default();
    let ready_path = PathBuf::from(&ready_path_raw);
    let tmp_path = ready_path.with_extension("ready.tmp");
    let pid = std::process::id();
    let payload = format!("READY\nrun_id={run_id}\nstage={stage}\npid={pid}\ndetail={detail}\n");

    if let Some(parent) = ready_path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = fs::create_dir_all(parent)
    {
        tracing::warn!(error = %err, "fault boundary failed to create ready marker parent dir");
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(payload.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, &ready_path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        tracing::warn!(
            error = %err,
            stage,
            "fault boundary failed to publish ready marker"
        );
        return;
    }

    // Park indefinitely before crossing the persistence boundary so the parent process observes
    // the live child via `try_wait()` and terminates it externally with an OS kill signal.
    loop {
        std::thread::park();
    }
}

/// Zero-cost no-op compiled in all default and release builds without `fault-injection`.
#[cfg(not(feature = "fault-injection"))]
#[inline(always)]
pub fn notify_and_park_if_armed(_stage: &str, _detail: &str) {}

#[cfg(feature = "fault-injection")]
pub mod observer;
