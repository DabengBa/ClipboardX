#![forbid(unsafe_code)]

//! The setup program runs this worker before changing Windows registration.

use cbx_updater::installer::compute_stream_sha256;
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cbx_config::AppPaths;
use cbx_domain::OsKind;
use cbx_platform::{
    lock_windows_install_image, replace_windows_install_image,
    windows_registered_installation_matches,
};
use cbx_updater::windows_msi::{SETUP_OWNER, SETUP_STATE_DIR};
use cbx_updater::{UpdateSessionLock, try_acquire_update_session_lock};

const IMAGE: &str = "ClipboardX.exe";
const UNINSTALLER: &str = "Uninstall.exe";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ClipboardX Setup: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    if OsKind::from_std_env() != OsKind::Windows {
        return Err("Windows setup is unavailable on this platform".into());
    }
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [mode, root, payload, digest, uninstall, legacy] if mode == "install" => {
            let payload = Path::new(payload);
            let digest = digest.to_str().ok_or("invalid package digest")?;
            verify_image(payload, digest)?;
            let root = Path::new(root);
            let _sessions = lock_update_sessions(root)?;
            let context = Setup::open(root, Some(legacy == "legacy"))?;
            context.install(payload, digest, Path::new(uninstall))
        }
        [mode, root] if mode == "uninstall" => {
            let root = Path::new(root);
            let _sessions = lock_update_sessions(root)?;
            Setup::open(root, None)?.uninstall()
        }
        _ => Err("invalid setup worker arguments".into()),
    }
}

fn lock_update_sessions(root: &Path) -> Result<Vec<UpdateSessionLock>> {
    fn take(path: &Path) -> Result<UpdateSessionLock> {
        try_acquire_update_session_lock(path)
            .ok_or_else(|| "ClipboardX is running or an update owns the session".into())
    }

    let defaults = AppPaths::resolve_for_os(OsKind::Windows, |key| std::env::var_os(key))?;
    let mut acquired = vec![take(&defaults.data_dir)?];
    let mut known = BTreeSet::from([defaults.data_dir.canonicalize()?]);
    let installed = root.join(IMAGE);
    // Resolve both the installed default and any external override in the installer environment.
    for honor_override in [false, true] {
        let paths = AppPaths::resolve_with_inputs(OsKind::Windows, &[], Some(&installed), |key| {
            if key == "CLIPBOARDX_DATA_DIR" && !honor_override {
                None
            } else {
                std::env::var_os(key)
            }
        })?;
        let data_dir = paths.data_dir;
        let identity = match data_dir.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => data_dir.clone(),
            Err(error) => return Err(error.into()),
        };
        if !known.contains(&identity) {
            acquired.push(take(&data_dir)?);
            known.insert(data_dir.canonicalize()?);
        }
    }
    Ok(acquired)
}

fn existing(path: &Path, directory: bool) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta)
            if !meta.file_type().is_symlink()
                && (if directory {
                    meta.is_dir()
                } else {
                    meta.is_file()
                }) =>
        {
            Ok(true)
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unexpected setup file type",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn remove_owned_file(path: &Path) -> io::Result<()> {
    if existing(path, false)? {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn validate_unowned_root(root: &Path, install: Option<bool>) -> Result<()> {
    let legacy = install.ok_or("unmanaged installation directory")?;
    if legacy
        && windows_registered_installation_matches(root)?
        && existing(&root.join(IMAGE), false)?
        && existing(&root.join(UNINSTALLER), false)?
    {
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        if entry?.file_name() != SETUP_STATE_DIR {
            return Err("installation folder contains unmanaged files".into());
        }
    }
    Ok(())
}

struct Setup {
    root: PathBuf,
    state: PathBuf,
    _lock: File,
}

impl Setup {
    fn open(root: &Path, install: Option<bool>) -> Result<Self> {
        if !root.is_absolute() || root.parent().is_none() {
            return Err("setup requires a dedicated absolute installation folder".into());
        }
        if !existing(root, true)? {
            if install.is_none() {
                return Err("installation directory no longer exists".into());
            }
            fs::create_dir_all(root)?;
        }
        let root = root.canonicalize()?;
        let state = root.join(SETUP_STATE_DIR);
        let owner = state.join("owner");
        if !existing(&state, true)? {
            validate_unowned_root(&root, install)?;
            match fs::create_dir(&state) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    existing(&state, true)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let lock_path = state.join("lock");
        existing(&lock_path, false)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        lock.try_lock()
            .map_err(|_| "another setup owns this installation")?;
        if !existing(&owner, false)? {
            validate_unowned_root(&root, install)?;
            for entry in fs::read_dir(&state)? {
                let entry = entry?;
                if entry.file_name() != "lock" && entry.file_name() != "owner.pending" {
                    return Err("installation state contains an unmanaged file".into());
                }
                existing(&entry.path(), false)?;
            }
            let pending = state.join("owner.pending");
            remove_owned_file(&pending)?;
            let mut marker = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&pending)?;
            marker.write_all(SETUP_OWNER.as_bytes())?;
            marker.sync_all()?;
            drop(marker);
            replace_windows_install_image(&owner, &pending, None)?;
        } else if fs::read_to_string(&owner)? != SETUP_OWNER {
            return Err("installation state has no valid owner marker".into());
        }
        Ok(Self {
            root,
            state,
            _lock: lock,
        })
    }

    fn install(&self, payload: &Path, digest: &str, uninstaller: &Path) -> Result<()> {
        self.recover_transaction()?;
        let result = self.place_images(payload, digest, uninstaller);
        if let Err(recovery) = self.recover_transaction() {
            if let Err(cause) = result {
                return Err(format!("setup failed: {cause}; recovery pending: {recovery}").into());
            }
            return Err(recovery);
        }
        result
    }

    fn recover_transaction(&self) -> Result<()> {
        let image = self.root.join(IMAGE);
        let prepared = self.state.join("prepared.exe");
        let previous = self.state.join("previous.exe");
        // Only a fully synchronized snapshot can reach the prepared name. A crash
        // can leave it on either side of the live image replacement.
        if existing(&prepared, false)? {
            if !existing(&image, false)? {
                replace_windows_install_image(&image, &prepared, None)?;
            } else if compute_stream_sha256(File::open(&image)?)?
                == compute_stream_sha256(File::open(&prepared)?)?
            {
                remove_owned_file(&prepared)?;
            } else {
                existing(&previous, false)?;
                fs::rename(&prepared, &previous)?;
            }
        }
        let old_uninstaller = self.state.join("displaced-uninstaller.exe");
        let uninstaller = self.root.join(UNINSTALLER);
        if existing(&old_uninstaller, false)? && !existing(&uninstaller, false)? {
            replace_windows_install_image(&uninstaller, &old_uninstaller, None)?;
        }
        for name in [
            "incoming.exe",
            "incoming-backup.exe",
            "incoming-uninstaller.exe",
            "displaced.exe",
            "displaced-uninstaller.exe",
        ] {
            remove_owned_file(&self.state.join(name))?;
        }
        Ok(())
    }

    fn place_images(&self, payload: &Path, digest: &str, uninstaller: &Path) -> Result<()> {
        let image = self.root.join(IMAGE);
        let previous = self.state.join("previous.exe");
        let staged = self.state.join("incoming.exe");
        let staged_uninstaller = self.state.join("incoming-uninstaller.exe");
        let prepared = self.state.join("prepared.exe");
        if !existing(&image, false)? && existing(&previous, false)? {
            copy_new_synced(&previous, &staged, None)?;
            replace_windows_install_image(&image, &staged, None)?;
        }
        let image_guard = if existing(&image, false)? {
            Some(lock_windows_install_image(&image)?)
        } else {
            None
        };
        let same_payload = image_guard.is_some() && verify_image(&image, digest).is_ok();
        if !same_payload {
            copy_new_synced(payload, &staged, Some(digest))?;
        }
        copy_new_synced(uninstaller, &staged_uninstaller, None)?;
        replace_existing_or_place(
            &self.root.join(UNINSTALLER),
            &staged_uninstaller,
            &self.state.join("displaced-uninstaller.exe"),
        )?;
        if same_payload {
            return Ok(());
        }
        if image_guard.is_some() {
            existing(&previous, false)?;
            let pending = self.state.join("incoming-backup.exe");
            copy_new_synced(&image, &pending, None)?;
            replace_windows_install_image(&prepared, &pending, None)?;
        }
        replace_existing_or_place(&image, &staged, &self.state.join("displaced.exe"))?;
        if image_guard.is_some() {
            fs::rename(&prepared, &previous)?;
        }
        Ok(())
    }

    fn uninstall(self) -> Result<()> {
        let image = self.root.join(IMAGE);
        let guard = if existing(&image, false)? {
            Some(lock_windows_install_image(&image)?)
        } else {
            None
        };
        let retired = self.state.join("retired.exe");
        if guard.is_some() {
            remove_owned_file(&retired)?;
            replace_windows_install_image(&retired, &image, None)?;
        }
        drop(guard);
        for name in [
            "incoming.exe",
            "incoming-uninstaller.exe",
            "incoming-backup.exe",
            "previous.exe",
            "displaced.exe",
            "displaced-uninstaller.exe",
            "retired.exe",
            "prepared.exe",
        ] {
            remove_owned_file(&self.state.join(name))?;
        }
        // Keep the stable lock inode and owner marker. Removing either while another setup has an
        // open handle would allow independent locks for the same installation.
        Ok(())
    }
}

fn replace_existing_or_place(target: &Path, source: &Path, displaced: &Path) -> Result<()> {
    if existing(target, false)? {
        remove_owned_file(displaced)?;
        replace_windows_install_image(target, source, Some(displaced))?;
    } else {
        replace_windows_install_image(target, source, None)?;
    }
    Ok(())
}

fn verify_image(path: &Path, digest: &str) -> Result<()> {
    if !existing(path, false)? {
        return Err("installer payload is missing".into());
    }
    let mut file = File::open(path)?;
    let mut magic = [0; 2];
    file.read_exact(&mut magic)?;
    if &magic != b"MZ"
        || !compute_stream_sha256(magic.as_slice().chain(file))?.eq_ignore_ascii_case(digest)
    {
        return Err("installer payload digest mismatch".into());
    }
    Ok(())
}

fn copy_new_synced(source: &Path, staged: &Path, digest: Option<&str>) -> Result<()> {
    remove_owned_file(staged)?;
    let mut input = File::open(source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staged)?;
    io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    drop(output);
    if let Some(digest) = digest {
        verify_image(staged, digest)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new() -> io::Result<Self> {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("cbx-setup-test-{}-{id}", std::process::id()));
            fs::create_dir(&root)?;
            Ok(Self(root))
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).expect("remove isolated setup fixture");
        }
    }

    #[test]
    #[cfg_attr(not(windows), ignore = "requires native Windows file replacement")]
    fn failed_upgrade_preserves_previous_generation_and_discards_scratch() -> Result<()> {
        let sandbox = Sandbox::new()?;
        let root = sandbox.0.join("install");
        let setup = Setup::open(&root, Some(false))?;
        let previous = setup.state.join("previous.exe");
        let image = root.join(IMAGE);
        let source = sandbox.0.join("candidate");
        fs::write(&previous, b"MZfallback")?;
        fs::write(&image, b"MZcurrent")?;
        fs::write(&source, b"MZcandidate")?;
        let digest = cbx_storage::sha256_hex(b"MZcandidate");
        assert!(
            setup
                .install(&source, &digest, &sandbox.0.join("missing"))
                .is_err()
        );
        assert_eq!(fs::read(&image)?, b"MZcurrent");
        assert_eq!(fs::read(&previous)?, b"MZfallback");
        assert!(!setup.state.join("incoming.exe").exists());
        assert!(!setup.state.join("incoming-backup.exe").exists());
        let uninstall = sandbox.0.join("uninstaller");
        fs::write(&uninstall, b"MZuninstaller")?;
        setup.install(&source, &digest, &uninstall)?;
        setup.install(&source, &digest, &uninstall)?;
        assert_eq!(fs::read(&image)?, b"MZcandidate");
        assert_eq!(fs::read(&previous)?, b"MZcurrent");
        fs::rename(&image, setup.state.join("prepared.exe"))?;
        fs::rename(
            root.join(UNINSTALLER),
            setup.state.join("displaced-uninstaller.exe"),
        )?;
        setup.recover_transaction()?;
        assert_eq!(fs::read(&image)?, b"MZcandidate");
        assert_eq!(fs::read(root.join(UNINSTALLER))?, b"MZuninstaller");
        assert_eq!(fs::read(&previous)?, b"MZcurrent");
        Ok(())
    }

    #[test]
    fn prepared_snapshot_is_only_promoted_after_the_live_image_changes() -> Result<()> {
        let sandbox = Sandbox::new()?;
        let root = sandbox.0.clone();
        let state = root.join(SETUP_STATE_DIR);
        fs::create_dir(&state)?;
        let setup = Setup {
            _lock: File::create(state.join("lock"))?,
            root: root.clone(),
            state: state.clone(),
        };
        let prepared = state.join("prepared.exe");
        let previous = state.join("previous.exe");
        let image = root.join(IMAGE);
        fs::write(&previous, b"MZfallback")?;
        fs::write(&image, b"MZcurrent")?;
        fs::write(state.join("incoming-backup.exe"), b"torn")?;
        setup.recover_transaction()?;
        assert_eq!(fs::read(&previous)?, b"MZfallback");
        fs::write(&prepared, b"MZcurrent")?;
        setup.recover_transaction()?;
        assert_eq!(fs::read(&previous)?, b"MZfallback");
        assert!(!prepared.exists());
        fs::write(&prepared, b"MZcurrent")?;
        fs::write(&image, b"MZcandidate")?;
        setup.recover_transaction()?;
        setup.recover_transaction()?;
        assert_eq!(fs::read(&previous)?, b"MZcurrent");
        assert_eq!(fs::read(&image)?, b"MZcandidate");
        assert!(!prepared.exists());
        Ok(())
    }
}
