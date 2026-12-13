//! Isolated directories shared by integration tests.
use std::fs;
use std::path::{Path, PathBuf};

pub struct TempDirGuard(PathBuf);

impl TempDirGuard {
    pub fn new(label: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "cbx_{label}_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
