//! Bounded subprocess teardown for owned OCR children.

use std::io;
use std::process::{ChildStdin, ChildStdout, Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use process_wrap::std::{ChildWrapper, CommandWrap, CreationFlags, JobObject, KillOnDrop};
#[cfg(not(windows))]
use std::process::Child;
#[cfg(unix)]
use std::process::Stdio;

pub(crate) struct OwnedChild {
    #[cfg(windows)]
    child: Box<dyn ChildWrapper>,
    #[cfg(not(windows))]
    child: Child,
}

impl OwnedChild {
    pub(crate) fn spawn(command: Command) -> io::Result<Self> {
        #[cfg(windows)]
        let child = {
            // The job wrapper suspends the process until assignment succeeds.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let wrapped = CommandWrap::from(command)
                .wrap(CreationFlags(CREATE_NO_WINDOW))
                .wrap(JobObject)
                .wrap(KillOnDrop)
                .spawn()?;
            // Remove the outer blocking drop wrapper, retaining the job and its
            // kernel kill-on-close policy. Reaping below has an explicit deadline.
            wrapped.into_inner()
        };
        #[cfg(not(windows))]
        let child = {
            let mut command = command;
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                command.process_group(0);
            }
            // A concurrent fork may briefly retain a writer for the freshly installed plugin.
            let mut delays = [10, 20, 40, 80, 120].into_iter();
            loop {
                match command.spawn() {
                    Ok(child) => break child,
                    Err(err)
                        if err.kind() == io::ErrorKind::ExecutableFileBusy
                            || err.raw_os_error() == Some(26) =>
                    {
                        let Some(ms) = delays.next() else {
                            return Err(err);
                        };
                        thread::sleep(Duration::from_millis(ms));
                    }
                    Err(err) => return Err(err),
                }
            }
        };
        Ok(Self { child })
    }

    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        #[cfg(windows)]
        return self.child.stdin().take();
        #[cfg(not(windows))]
        return self.child.stdin.take();
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        #[cfg(windows)]
        return self.child.stdout().take();
        #[cfg(not(windows))]
        return self.child.stdout.take();
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    #[cfg(windows)]
    pub(crate) fn stop(&mut self) {
        if let Err(error) = self.child.start_kill() {
            tracing::warn!(%error, "OCR job termination failed; relying on job close");
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(None) => {
                    tracing::warn!("OCR process tree did not exit before the termination deadline");
                    return;
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to observe owned OCR process tree exit");
                    return;
                }
            }
        }
    }

    #[cfg(not(windows))]
    pub(crate) fn stop(&mut self) {
        #[cfg(unix)]
        {
            // The unreaped child reserves its pid, which is also the process-group id.
            let mut signal = Command::new("kill");
            signal.args(["-s", "KILL", "--", &format!("-{}", self.child.id())]);
            run_termination_helper(signal, Duration::from_millis(250));
        }
        if let Err(err) = self.child.kill() {
            tracing::debug!(error = %err, "OCR child termination call did not succeed");
        }
        if let Err(err) = self.child.wait() {
            tracing::warn!(error = %err, "failed to reap owned OCR subprocess");
        }
    }
}

#[cfg(unix)]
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
