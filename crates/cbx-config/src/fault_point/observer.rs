//! Correlate a parked fault child with its exact boundary before external termination.
use super::{ENV_FAULT_FILTER, ENV_FAULT_READY_FILE, ENV_FAULT_RUN_ID, ENV_FAULT_STAGE};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

pub struct BoundaryHit {
    pub run_id: String,
    pub stage: String,
    pub pid: u32,
    pub detail: String,
    pub status: ExitStatus,
}

struct Pending<'a> {
    child: Child,
    marker: &'a Path,
    finished: bool,
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl Pending<'_> {
    fn finish(&mut self) -> io::Result<ExitStatus> {
        if self.child.try_wait()?.is_none() {
            self.child.kill()?;
        }
        let status = self.child.wait()?;
        let marker = remove(self.marker);
        remove(&self.marker.with_extension("ready.tmp"))?;
        marker?;
        self.finished = true;
        Ok(status)
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if !self.finished
            && let Err(error) = self.finish()
        {
            tracing::error!(%error, "failed to reap fault child or remove its marker");
        }
    }
}

fn validate<'a>(
    raw: &'a str,
    run: &str,
    stage: &str,
    pid: u32,
    filter: &str,
) -> io::Result<&'a str> {
    let prefix = format!("READY\nrun_id={run}\nstage={stage}\npid={pid}\ndetail=");
    raw.strip_prefix(&prefix)
        .and_then(|tail| tail.strip_suffix('\n'))
        .filter(|detail| !detail.contains(['\r', '\n']) && detail.contains(filter))
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("invalid fault receipt for {run}/{stage}/{pid}"),
            )
        })
}

pub fn observe(
    cmd: &mut Command,
    marker: &Path,
    run: &str,
    stage: &str,
    filter: &str,
    timeout: Duration,
    before_kill: impl FnOnce(),
) -> io::Result<BoundaryHit> {
    let tmp = marker.with_extension("ready.tmp");
    if run.is_empty()
        || stage.is_empty()
        || run.contains(['\r', '\n'])
        || stage.contains(['\r', '\n'])
        || tmp == marker
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid fault identity",
        ));
    }
    if marker.try_exists()? || tmp.try_exists()? {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "stale fault marker",
        ));
    }
    let child = cmd
        .env(ENV_FAULT_STAGE, stage)
        .env(ENV_FAULT_READY_FILE, marker)
        .env(ENV_FAULT_RUN_ID, run)
        .env(ENV_FAULT_FILTER, filter)
        .spawn()?;
    let pid = child.id();
    let mut pending = Pending {
        child,
        marker,
        finished: false,
    };
    let start = Instant::now();
    let result = (|| loop {
        if let Some(status) = pending.child.try_wait()? {
            return Err(io::Error::other(format!(
                "premature exit {run}/{stage}/{pid}: {status}"
            )));
        }
        if start.elapsed() >= timeout {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!("missing fault receipt for {run}/{stage}/{pid}"),
            ));
        }
        match fs::read_to_string(marker) {
            Ok(raw) => {
                let detail = validate(&raw, run, stage, pid, filter)?.to_owned();
                if pending.child.try_wait()?.is_some() {
                    return Err(io::Error::other("fault child did not stay parked"));
                }
                before_kill();
                break Ok(detail);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => return Err(e),
        }
    })();
    let status = pending.finish()?;
    let detail = result?;
    if status.success() {
        return Err(io::Error::other("fault child exited successfully"));
    }
    println!(
        "FAULT_BOUNDARY_HIT run_id={run} stage={stage} child_pid={pid} detail={detail} killed_status={status} reaped=true marker_removed=true"
    );
    Ok(BoundaryHit {
        run_id: run.to_owned(),
        stage: stage.to_owned(),
        pid,
        detail,
        status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const MODE: &str = "CBX_FAULT_OBSERVER_TEST_MODE";

    #[test]
    fn receipt_requires_one_exact_identity_and_matching_detail() {
        let good = "READY\nrun_id=x\nstage=expected\npid=1\ndetail=ok\n";
        assert_eq!(validate(good, "x", "expected", 1, "ok").ok(), Some("ok"));
        for bad in [
            good.replace("stage=", "stage=wrong\nstage="),
            good.replace("run_id=x", "run_id=y"),
            good.replace("pid=1", "pid=2"),
            good.replace("ok", "other"),
            good.replace("READY", "waiting"),
            good.replace("detail=", ""),
            format!("{good}pid=1\n"),
        ] {
            assert!(validate(&bad, "x", "expected", 1, "ok").is_err());
        }
    }

    #[test]
    fn controlled_child() -> io::Result<()> {
        let Ok(mode) = std::env::var(MODE) else {
            return Ok(());
        };
        let marker = std::path::PathBuf::from(
            std::env::var_os(ENV_FAULT_READY_FILE)
                .ok_or_else(|| io::Error::other("missing path"))?,
        );
        let tmp = marker.with_extension("ready.tmp");
        let pid = std::process::id();
        fs::write(marker.with_extension("started"), pid.to_string())?;
        if mode == "exit" {
            return Ok(());
        }
        if mode == "valid" {
            super::super::notify_and_park_if_armed("expected", "ok");
        }
        fs::write(
            &tmp,
            format!("READY\nrun_id=run\nstage=wrong\npid={pid}\ndetail=ok\n"),
        )?;
        if mode == "wrong" {
            fs::rename(tmp, marker)?;
        }
        std::thread::sleep(Duration::from_secs(10));
        Ok(())
    }

    #[test]
    fn failed_observations_reap_the_child_and_remove_partial_markers() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "cbx-receipt-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir(&dir)?;
        let marker = dir.join("boundary.marker");
        let started = marker.with_extension("started");
        for (mode, expected) in [
            ("wrong", Some(ErrorKind::InvalidData)),
            ("missing", Some(ErrorKind::TimedOut)),
            ("exit", Some(ErrorKind::Other)),
            ("valid", None),
        ] {
            let mut cmd = Command::new(std::env::current_exe()?);
            cmd.args(["--exact", "fault_point::observer::tests::controlled_child"])
                .env(MODE, mode);
            let mut armed = false;
            let result = observe(
                &mut cmd,
                &marker,
                "run",
                "expected",
                "ok",
                Duration::from_secs(3),
                || armed = true,
            );
            let pid = fs::read_to_string(&started)?;
            assert_eq!(result.as_ref().err().map(io::Error::kind), expected);
            assert_eq!(armed, expected.is_none());
            if let Ok(hit) = result {
                assert_eq!(hit.pid.to_string(), pid);
            }
            fs::remove_file(&started)?;
            assert!(fs::read_dir(&dir)?.next().is_none());
            println!("mode={mode} pid={pid} expected={expected:?} armed={armed} residue=0");
        }
        fs::write(&marker, "stale")?;
        assert!(
            matches!(observe(&mut Command::new(std::env::current_exe()?),&marker,"run","expected","ok",Duration::ZERO,||{}),Err(e) if e.kind()==ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read_to_string(&marker)?, "stale");
        fs::remove_file(marker)?;
        fs::remove_dir(dir)
    }
}
