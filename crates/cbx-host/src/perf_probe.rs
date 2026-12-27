//! Data ownership and corpus options for the opt-in performance probe.

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};

use cbx_config::{AppPaths, DataDirSource};
use cbx_domain::ClipboardXError;

/// A new directory reserved for exactly one probe runtime.
pub struct PerfProbeDirectory {
    path: PathBuf,
    claimed: Cell<bool>,
}

impl PerfProbeDirectory {
    /// Atomically creates a new leaf in an existing directory. Existing directories and links are
    /// refused, including empty directories, so previous runs and user data cannot be reused.
    pub fn create(path: &Path) -> Result<Self, ClipboardXError> {
        let name = path.file_name().ok_or_else(|| {
            ClipboardXError::validation("performance probe requires a new data directory name")
        })?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = parent.canonicalize().map_err(|error| {
            ClipboardXError::config(format!("resolve performance probe parent: {error}"))
        })?;
        let path = parent.join(name);
        fs::create_dir(&path).map_err(|error| {
            ClipboardXError::config(format!("create new performance probe directory: {error}"))
        })?;
        Ok(Self {
            path,
            claimed: Cell::new(false),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn claim(&self) -> Result<AppPaths, ClipboardXError> {
        if self.claimed.replace(true) {
            return Err(ClipboardXError::validation(
                "performance probe directory has already been claimed",
            ));
        }
        let path_check_error = |error: std::io::Error| {
            ClipboardXError::config(format!("verify new performance probe directory: {error}"))
        };
        let metadata = fs::symlink_metadata(&self.path).map_err(path_check_error)?;
        if !metadata.is_dir()
            || fs::read_dir(&self.path)
                .map_err(path_check_error)?
                .next()
                .transpose()
                .map_err(path_check_error)?
                .is_some()
        {
            return Err(ClipboardXError::validation(
                "performance probe requires the newly reserved directory to remain empty",
            ));
        }
        Ok(AppPaths::from_root_with_meta(
            self.path.clone(),
            self.path.clone(),
            DataDirSource::CliArg,
        ))
    }
}

/// Independently seeded history corpora for the host and rendering comparisons.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PerfProbeSeed {
    Empty,
    History40,
    History51,
    History51Image,
}

#[derive(Clone, Copy, Debug)]
pub struct PerfProbeHostOptions {
    pub seed: PerfProbeSeed,
    pub listener: bool,
    /// Explicit operator declaration that the session clipboard belongs to the probe.
    pub isolated_listener: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::IsolatedTestDir;

    #[test]
    fn probe_does_not_claim_existing_or_modified_directories() {
        let parent = IsolatedTestDir::new("perf-probe-directory");
        assert!(PerfProbeDirectory::create(&parent.path()).is_err());
        let unused =
            PerfProbeDirectory::create(&parent.path().join("unused")).expect("reserve new path");
        fs::write(unused.path().join("existing-data"), "keep")
            .expect("introduce an unrelated file");
        assert!(unused.claim().is_err());
        assert_eq!(
            fs::read_to_string(unused.path().join("existing-data")).expect("read existing file"),
            "keep"
        );
        let fresh =
            PerfProbeDirectory::create(&parent.path().join("fresh")).expect("reserve second path");
        let paths = fresh.claim().expect("claim fresh path");
        assert_eq!(paths.data_dir, fresh.path());
        assert!(fresh.claim().is_err());
    }
}
