//! Bounded subprocess teardown for owned archive and OCR children.

use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Caller retains the child handle and has not reaped the process.
pub(crate) fn terminate_owned_child(child: &mut Child) {
    #[cfg(unix)]
    {
        // The unreaped child reserves its pid, which is also the process-group id.
        let mut signal = Command::new("kill");
        signal.args(["-s", "KILL", "--", &format!("-{}", child.id())]);
        run_termination_helper(signal, Duration::from_millis(250));
    }
    #[cfg(windows)]
    if child.try_wait().is_ok_and(|status| status.is_none()) {
        let mut tree = Command::new("taskkill");
        tree.args(["/PID", &child.id().to_string(), "/T", "/F"]);
        crate::plugin::apply_default_background_flags(&mut tree, None);
        run_termination_helper(tree, Duration::from_secs(1));
    }
    if let Err(err) = child.kill() {
        tracing::debug!(error = %err, "OCR child termination call did not succeed");
    }
    if let Err(err) = child.wait() {
        tracing::warn!(error = %err, "failed to reap owned OCR subprocess");
    }
}

fn run_termination_helper(mut command: Command, timeout: Duration) {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut helper = match command.spawn() {
        Ok(helper) => helper,
        Err(err) => {
            tracing::warn!(error = %err, "OCR process-tree helper unavailable");
            return;
        }
    };
    let deadline = Instant::now() + timeout;
    loop {
        match helper.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    tracing::debug!("OCR process-tree helper did not confirm termination");
                }
                return;
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => break,
        }
    }
    if let Err(err) = helper.kill() {
        tracing::debug!(error = %err, "OCR process-tree helper termination call did not succeed");
    }
    if let Err(err) = helper.wait() {
        tracing::warn!(error = %err, "failed to reap OCR process-tree helper");
    }
}
