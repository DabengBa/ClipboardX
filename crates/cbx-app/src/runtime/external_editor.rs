//! Lossless external text editor bridge writing temporary scratch files by detected syntax
//! extension, waiting for editor window termination off the UI thread, and persisting modified
//! content into `derived_text` with strict RAII scratch-file cleanup.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_engine::CoreEngineActor;
use cbx_model::{ClipItemId, ClipboardPayload, SmartSubtype};
use cbx_platform::{
    SystemBackend, build_configured_editor_invocation, is_async_launcher_editor,
    write_private_scratch_file,
};

use super::config_persister::push_toast_to_slot;
use super::{
    AppRuntime, ModalDialogGuard, PendingToastSlot, UiEvent, UiWakeupSlot, trigger_ui_wakeup,
};

static SCRATCH_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// RAII guard guaranteeing temporary scratch files are deleted from `editor_scratch/`
/// regardless of whether launching, waiting, or reading the external editor succeeds or fails,
/// unless explicitly disarmed for detached asynchronous OS launchers (`xdg-open`).
struct ScratchFileGuard {
    path: PathBuf,
    armed: bool,
}

impl ScratchFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ScratchFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Maps a clip's [`SmartSubtype`] and optional detected language identifier to a syntax-friendly
/// scratch file extension without leading dot (defaults to `"txt"`).
pub(crate) fn resolve_scratch_extension(
    subtype: SmartSubtype,
    detected_lang: Option<&str>,
) -> &'static str {
    match subtype {
        SmartSubtype::Json => "json",
        SmartSubtype::Url => "txt",
        SmartSubtype::Code => {
            let normalized = detected_lang.unwrap_or("").trim().to_ascii_lowercase();
            match normalized.as_str() {
                "rust" | "rs" => "rs",
                "python" | "py" => "py",
                "typescript" | "ts" => "ts",
                "tsx" => "tsx",
                "javascript" | "js" => "js",
                "jsx" => "jsx",
                "go" | "golang" => "go",
                "sql" | "postgres" | "pgsql" => "sql",
                "shell" | "bash" | "sh" | "zsh" => "sh",
                "html" | "htm" => "html",
                "css" | "scss" => "css",
                "toml" => "toml",
                "yaml" | "yml" => "yaml",
                "markdown" | "md" => "md",
                "c" => "c",
                "cpp" | "c++" | "cxx" => "cpp",
                "java" => "java",
                "kotlin" | "kt" => "kt",
                "swift" => "swift",
                "ruby" | "rb" => "rb",
                "php" => "php",
                "xml" => "xml",
                _ => "txt",
            }
        }
        SmartSubtype::Plain
        | SmartSubtype::Color
        | SmartSubtype::Timestamp
        | SmartSubtype::Base64
        | SmartSubtype::Jwt => "txt",
    }
}

/// Resolves the executable and argument list used to open `file_path` in an external editor
/// and block until editing finishes, preferring `configured_cmd` and falling back to the active
/// platform [`SystemBackend::default_text_editor_command`].
pub(crate) fn build_external_editor_invocation(
    system: &dyn SystemBackend,
    configured_cmd: &str,
    file_path: &Path,
) -> Result<(String, Vec<String>), String> {
    let trimmed = configured_cmd.trim();
    if !trimmed.is_empty() {
        let file_str = file_path.to_string_lossy();
        return build_configured_editor_invocation(trimmed, &file_str);
    }
    Ok(system.default_text_editor_command(file_path))
}

struct ExternalEditorSessionDeps {
    engine: CoreEngineActor,
    data_dir: PathBuf,
    system: Arc<dyn SystemBackend>,
    configured_cmd: String,
    id: ClipItemId,
    toast_slot: PendingToastSlot,
    ui_tx: Sender<UiEvent>,
    ui_wakeup: UiWakeupSlot,
    _session_guard: ModalDialogGuard,
}

fn build_unique_scratch_file_path(data_dir: &Path, id: ClipItemId, ext: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SCRATCH_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    data_dir.join("editor_scratch").join(format!(
        "clip-{}-{}-{nanos}-{seq}.{ext}",
        id.0,
        std::process::id()
    ))
}

fn run_external_editor_session(deps: ExternalEditorSessionDeps) {
    let ExternalEditorSessionDeps {
        engine,
        data_dir,
        system,
        configured_cmd,
        id,
        toast_slot,
        ui_tx,
        ui_wakeup,
        _session_guard,
    } = deps;

    let (subtype, detected_lang) = engine
        .load_cold_clip(id)
        .map(|item| (item.summary.subtype, item.summary.detected_lang))
        .unwrap_or((SmartSubtype::Plain, None));

    let initial_text = match engine.load_paste_payload(id, true) {
        Ok(ClipboardPayload::Text { plain }) | Ok(ClipboardPayload::RichText { plain, .. }) => {
            plain
        }
        Ok(_) => return,
        Err(err) => {
            tracing::warn!(
                item_id = id.0,
                error = %err,
                "failed to load clip text payload for external editor"
            );
            return;
        }
    };

    let ext = resolve_scratch_extension(subtype, detected_lang.as_deref());
    let scratch_path = build_unique_scratch_file_path(&data_dir, id, ext);
    let mut cleanup_guard = ScratchFileGuard::new(scratch_path.clone());
    if let Err(err) = write_private_scratch_file(&scratch_path, initial_text.as_bytes()) {
        tracing::warn!(
            item_id = id.0,
            error = %err,
            "failed to write temporary scratch file for external editor"
        );
        push_toast_to_slot(
            &toast_slot,
            &ui_tx,
            &ui_wakeup,
            crate::t!(
                "editor.external_launch_failed_toast",
                error = err.to_string()
            )
            .into_owned(),
        );
        return;
    }

    let (program, args) =
        match build_external_editor_invocation(system.as_ref(), &configured_cmd, &scratch_path) {
            Ok(inv) => inv,
            Err(err) => {
                tracing::warn!(error = %err, "invalid external editor command configuration");
                push_toast_to_slot(
                    &toast_slot,
                    &ui_tx,
                    &ui_wakeup,
                    crate::t!("editor.external_launch_failed_toast", error = err).into_owned(),
                );
                return;
            }
        };

    match Command::new(&program).args(&args).status() {
        Ok(status) => {
            if !status.success() {
                let code_desc = status
                    .code()
                    .map_or_else(|| "terminated".to_owned(), |c| format!("exit {c}"));
                tracing::warn!(
                    program = %program,
                    code = status.code(),
                    "external editor exited with non-zero status; ignoring scratch changes"
                );
                push_toast_to_slot(
                    &toast_slot,
                    &ui_tx,
                    &ui_wakeup,
                    crate::t!(
                        "editor.external_launch_failed_toast",
                        error = format!("{program} ({code_desc})")
                    )
                    .into_owned(),
                );
                return;
            }
        }
        Err(err) => {
            tracing::warn!(
                program = %program,
                error = %err,
                "failed to spawn external text editor process"
            );
            push_toast_to_slot(
                &toast_slot,
                &ui_tx,
                &ui_wakeup,
                crate::t!(
                    "editor.external_launch_failed_toast",
                    error = format!("{program}: {err}")
                )
                .into_owned(),
            );
            return;
        }
    }

    // Detached OS launchers like `xdg-open` return exit status 0 immediately before the GUI
    // editor opens the file; disarm immediate deletion so the editor can read the scratch file
    // while periodic transient cache pruning reclaims it once stale.
    if is_async_launcher_editor(&program) {
        cleanup_guard.disarm();
        push_toast_to_slot(
            &toast_slot,
            &ui_tx,
            &ui_wakeup,
            crate::t!("editor.external_async_opened_toast").into_owned(),
        );
        return;
    }

    let Ok(modified) = fs::read_to_string(&scratch_path) else {
        tracing::warn!(
            item_id = id.0,
            "failed to read back scratch file after external editor closed"
        );
        return;
    };

    if modified.trim().is_empty() || modified == initial_text {
        return;
    }

    if let Err(err) = engine.set_derived_text(id, Some(modified)) {
        tracing::warn!(
            item_id = id.0,
            error = %err,
            "failed to persist external editor modifications into derived_text"
        );
        return;
    }

    push_toast_to_slot(
        &toast_slot,
        &ui_tx,
        &ui_wakeup,
        crate::t!("editor.external_updated_toast").into_owned(),
    );
    let _ = ui_tx.send(UiEvent::HistoryUpdated);
    trigger_ui_wakeup(&ui_wakeup);
}

impl AppRuntime {
    /// Returns `true` while any external text editor background session is waiting for close.
    pub fn has_active_external_editor(&self) -> bool {
        self.external_editor_depth.load(Ordering::Acquire) > 0
    }

    /// Launches an external text editor on a dedicated background worker thread for `id`,
    /// blocking that worker until the editor closes and writing any non-empty changes back
    /// into `derived_text` without touching original `RichText` or `NativeRaw` formats.
    pub fn open_in_external_editor(&self, id: ClipItemId) {
        let session_guard = ModalDialogGuard::acquire(Arc::clone(&self.external_editor_depth));
        let deps = ExternalEditorSessionDeps {
            engine: self.engine.clone(),
            data_dir: self.data_dir.clone(),
            system: Arc::clone(&self.platform.system),
            configured_cmd: self.snapshot_config().external_editor_command.clone(),
            id,
            toast_slot: Arc::clone(&self.pending_toast),
            ui_tx: self.ui_tx.clone(),
            ui_wakeup: Arc::clone(&self.ui_wakeup),
            _session_guard: session_guard,
        };
        let _ = thread::Builder::new()
            .name("clipboardx-external-editor".to_owned())
            .spawn(move || run_external_editor_session(deps));
    }
}

#[cfg(test)]
mod tests {
    use cbx_model::CapturedClipboardEvent;

    use super::*;

    #[test]
    fn resolve_scratch_extension_maps_subtypes_and_code_languages() {
        assert_eq!(resolve_scratch_extension(SmartSubtype::Json, None), "json");
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Url, Some("rust")),
            "txt"
        );
        assert_eq!(resolve_scratch_extension(SmartSubtype::Plain, None), "txt");
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("Rust")),
            "rs"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("Python")),
            "py"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("TypeScript")),
            "ts"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("JavaScript")),
            "js"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("Go")),
            "go"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("SQL")),
            "sql"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("Bash")),
            "sh"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("HTML")),
            "html"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("CSS")),
            "css"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("TOML")),
            "toml"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("YAML")),
            "yaml"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("Markdown")),
            "md"
        );
        assert_eq!(
            resolve_scratch_extension(SmartSubtype::Code, Some("unknown-lang")),
            "txt"
        );
    }

    #[test]
    fn parse_editor_command_tokens_handles_quotes_spaces_and_windows_backslashes() {
        use cbx_platform::parse_editor_command_tokens;

        let win_vscode = "\"C:\\Program Files\\Microsoft VS Code\\Code.exe\" --wait";
        assert_eq!(
            parse_editor_command_tokens(win_vscode),
            vec!["C:\\Program Files\\Microsoft VS Code\\Code.exe", "--wait"]
        );

        let mac_single =
            "'/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code' -w {file}";
        assert_eq!(
            parse_editor_command_tokens(mac_single),
            vec![
                "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code",
                "-w",
                "{file}"
            ]
        );

        let escaped_quote = "my-editor --title \"clip \\\"note\\\"\"";
        assert_eq!(
            parse_editor_command_tokens(escaped_quote),
            vec!["my-editor", "--title", "clip \"note\""]
        );

        assert!(parse_editor_command_tokens("   \t  ").is_empty());
    }

    #[test]
    fn build_external_editor_invocation_auto_injects_wait_and_supports_placeholder() {
        let bundle = cbx_platform::PlatformBundle::detect();
        let sample = Path::new("/tmp/editor_scratch/clip-7.rs");

        // Auto-injects `--wait` for VS Code, Zed, and Sublime Text when omitted.
        let (prog, args) = build_external_editor_invocation(
            bundle.system.as_ref(),
            "\"C:\\Program Files\\Microsoft VS Code\\Code.exe\"",
            sample,
        )
        .unwrap_or_default();
        assert_eq!(prog, "C:\\Program Files\\Microsoft VS Code\\Code.exe");
        assert_eq!(
            args,
            vec!["--wait".to_owned(), sample.to_string_lossy().into_owned()]
        );

        // Does not duplicate `--wait` when `-w` or `--wait` is already passed, and honors `{file}`.
        let (prog2, args2) = build_external_editor_invocation(
            bundle.system.as_ref(),
            "subl -w --new-window {file}",
            sample,
        )
        .unwrap_or_default();
        assert_eq!(prog2, "subl");
        assert_eq!(
            args2,
            vec![
                "-w".to_owned(),
                "--new-window".to_owned(),
                sample.to_string_lossy().into_owned()
            ]
        );

        let (prog3, args3) =
            build_external_editor_invocation(bundle.system.as_ref(), "zed", sample)
                .unwrap_or_default();
        assert_eq!(prog3, "zed");
        assert_eq!(
            args3,
            vec!["--wait".to_owned(), sample.to_string_lossy().into_owned()]
        );
    }

    #[test]
    fn build_external_editor_invocation_delegates_empty_cmd_to_system_backend_and_linux_env_chain()
    {
        use cbx_platform::resolve_linux_default_editor_command;

        let bundle = cbx_platform::PlatformBundle::detect();
        let sample = Path::new("/tmp/clip-1.txt");
        let expected_path = sample.to_string_lossy().into_owned();

        let delegated = build_external_editor_invocation(bundle.system.as_ref(), "   ", sample);
        assert_eq!(
            delegated,
            Ok(bundle.system.default_text_editor_command(sample))
        );

        // Linux prefers VISUAL over EDITOR, and auto-completes `--wait` if VISUAL is `code`.
        let linux_visual = resolve_linux_default_editor_command(sample, |k| match k {
            "VISUAL" => Some("code".to_owned()),
            "EDITOR" => Some("nano".to_owned()),
            _ => None,
        });
        assert_eq!(
            linux_visual,
            (
                "code".to_owned(),
                vec!["--wait".to_owned(), expected_path.clone()]
            )
        );

        // Linux falls back to EDITOR when VISUAL is unset/blank.
        let linux_editor = resolve_linux_default_editor_command(sample, |k| match k {
            "VISUAL" => Some("   ".to_owned()),
            "EDITOR" => Some("nvim -u NONE".to_owned()),
            _ => None,
        });
        assert_eq!(
            linux_editor,
            (
                "nvim".to_owned(),
                vec!["-u".to_owned(), "NONE".to_owned(), expected_path.clone()]
            )
        );

        // Linux falls back to xdg-open when neither VISUAL nor EDITOR is set.
        let linux_fallback = resolve_linux_default_editor_command(sample, |_| None);
        assert_eq!(linux_fallback, ("xdg-open".to_owned(), vec![expected_path]));
    }

    #[test]
    fn scratch_file_guard_deletes_temp_file_on_drop() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_scratch_guard_test_{}_{}",
            std::process::id(),
            SCRATCH_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::create_dir_all(&dir);
        let file_path = dir.join("clip-test.rs");
        assert!(fs::write(&file_path, b"fn main() {}").is_ok());
        assert!(file_path.is_file());
        {
            let _guard = ScratchFileGuard::new(file_path.clone());
        }
        assert!(!file_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_editor_session_writes_derived_text_preserves_rich_formats_and_cleans_scratch() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_ext_editor_e2e_{}_{}",
            std::process::id(),
            SCRATCH_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let Ok(rt) = AppRuntime::new_for_headless_ui_test(dir.clone()) else {
            let _ = fs::remove_dir_all(&dir);
            return;
        };

        let ingested = rt.engine.ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::RichText {
                plain: "original plain".to_owned(),
                html: Some("<b>original html</b>".to_owned()),
                rtf: Some("{\\rtf1 original}".to_owned()),
            },
            native_formats: Vec::new(),
            source_app_name: Some("Browser".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 1_700_000_100_000,
        });
        let Ok(Some(item_id)) = ingested else {
            rt.engine.shutdown();
            let _ = fs::remove_dir_all(&dir);
            return;
        };

        let fixture_path = dir.join("edited_fixture.txt");
        assert!(fs::write(&fixture_path, b"external-edited-line\nsecond-line").is_ok());

        // Fast cross-OS stub command (pure cmd.exe `copy` on Windows, `cp` on Unix; never powershell.exe).
        let stub_cmd = if std::env::consts::OS == "windows" {
            format!(
                "cmd.exe /d /c copy /y \"{}\" {{file}}",
                fixture_path.display()
            )
        } else {
            format!("cp \"{}\" {{file}}", fixture_path.display())
        };

        let session_guard = ModalDialogGuard::acquire(Arc::clone(&rt.external_editor_depth));
        assert!(rt.has_active_external_editor());
        run_external_editor_session(ExternalEditorSessionDeps {
            engine: rt.engine.clone(),
            data_dir: dir.clone(),
            system: Arc::clone(&rt.platform.system),
            configured_cmd: stub_cmd,
            id: item_id,
            toast_slot: Arc::clone(&rt.pending_toast),
            ui_tx: rt.ui_tx.clone(),
            ui_wakeup: Arc::clone(&rt.ui_wakeup),
            _session_guard: session_guard,
        });
        assert!(!rt.has_active_external_editor());

        let detail = rt.engine.load_cold_clip(item_id);
        assert!(detail.is_ok());
        if let Ok(clip) = detail {
            assert!(clip.summary.has_derived_text());
            assert!(
                clip.summary
                    .derived_text
                    .as_deref()
                    .unwrap_or("")
                    .contains("external-edited-line")
            );
            // Underlying canonical HTML/RTF formats remain intact for one-click restore.
            assert!(clip.formats.len() >= 2);
        }
        assert!(rt.take_pending_toast().is_some());

        // Verify RAII guard deleted every temporary file inside `editor_scratch/`.
        let remaining = fs::read_dir(dir.join("editor_scratch"))
            .map(|rd| rd.count())
            .unwrap_or(0);
        assert_eq!(remaining, 0);

        rt.shutdown_gracefully();
        rt.engine.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn counterexample_disarmed_scratch_guard_survives_for_async_launcher_and_prunes_when_stale() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_ext_editor_prune_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let scratch = dir.join("editor_scratch").join("clip-1.txt");
        assert!(write_private_scratch_file(&scratch, b"hello").is_ok());
        {
            let mut guard = ScratchFileGuard::new(scratch.clone());
            guard.disarm();
        }
        assert!(
            scratch.is_file(),
            "disarmed guard must leave scratch file readable for async OS launchers"
        );
        // Fresh files are kept for 1h window, while zero-age purge removes abandoned files.
        assert_eq!(
            crate::runtime::background_workers::prune_stale_editor_scratch_dir(
                &dir,
                std::time::Duration::from_secs(3600),
            ),
            0
        );
        assert!(scratch.is_file());
        assert_eq!(
            crate::runtime::background_workers::prune_stale_editor_scratch_dir(
                &dir,
                std::time::Duration::ZERO,
            ),
            1
        );
        assert!(!scratch.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
