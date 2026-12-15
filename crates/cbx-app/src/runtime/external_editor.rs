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
use cbx_model::{ClipItemId, ClipboardPayload, OsKind, SmartSubtype};

use super::config_persister::push_toast_to_slot;
use super::{AppRuntime, PendingToastSlot, UiEvent, UiWakeupSlot, trigger_ui_wakeup};

static SCRATCH_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// RAII guard guaranteeing temporary scratch files are deleted from `editor_scratch/`
/// regardless of whether launching, waiting, or reading the external editor succeeds or fails.
struct ScratchFileGuard {
    path: PathBuf,
}

impl ScratchFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for ScratchFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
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

/// Splits a user-configured editor command string into executable and argument tokens,
/// supporting single-quoted and double-quoted paths with spaces while preserving Windows
/// path backslashes (`\`).
pub(crate) fn parse_editor_command_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }

        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' && chars.peek() == Some(&'"') {
                let _ = chars.next();
                current.push('"');
            } else {
                current.push(ch);
            }
            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            other => {
                current.push(other);
                in_token = true;
            }
        }
    }

    if in_token {
        tokens.push(current);
    }

    tokens
}

fn editor_requires_auto_wait_flag(program: &str, existing_args: &[String]) -> bool {
    let has_wait = existing_args
        .iter()
        .any(|arg| arg == "--wait" || arg == "-w");
    if has_wait {
        return false;
    }
    let exe_name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    matches!(
        exe_name.as_str(),
        "code"
            | "code.exe"
            | "code.cmd"
            | "code-insiders"
            | "code-insiders.exe"
            | "zed"
            | "zed.exe"
            | "subl"
            | "subl.exe"
    )
}

fn build_configured_invocation(
    raw_cmd: &str,
    file_str: &str,
) -> Result<(String, Vec<String>), String> {
    let tokens = parse_editor_command_tokens(raw_cmd);
    let Some((program_raw, tail)) = tokens.split_first() else {
        return Err("external editor command contains no executable token".to_owned());
    };
    let program = program_raw.trim();
    if program.is_empty() {
        return Err("external editor executable name is empty".to_owned());
    }

    let raw_args = tail.to_vec();
    let mut final_args = Vec::with_capacity(raw_args.len() + 2);
    if editor_requires_auto_wait_flag(program, &raw_args) {
        final_args.push("--wait".to_owned());
    }

    let mut replaced_placeholder = false;
    for arg in raw_args {
        if arg.contains("{file}") {
            final_args.push(arg.replace("{file}", file_str));
            replaced_placeholder = true;
        } else {
            final_args.push(arg);
        }
    }

    if !replaced_placeholder {
        final_args.push(file_str.to_owned());
    }

    Ok((program.to_owned(), final_args))
}

/// Resolves the executable and argument list used to open `file_path` in an external editor
/// and block until editing finishes, driven purely by [`OsKind`] and `configured_cmd`.
pub(crate) fn build_external_editor_invocation(
    os: OsKind,
    configured_cmd: &str,
    file_path: &Path,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<(String, Vec<String>), String> {
    let file_str = file_path.to_string_lossy().into_owned();
    let trimmed = configured_cmd.trim();
    if !trimmed.is_empty() {
        return build_configured_invocation(trimmed, &file_str);
    }

    match os {
        OsKind::Windows => Ok(("notepad.exe".to_owned(), vec![file_str])),
        OsKind::MacOs => Ok((
            "open".to_owned(),
            vec!["-W".to_owned(), "-t".to_owned(), file_str],
        )),
        OsKind::Linux => {
            for var_name in ["VISUAL", "EDITOR"] {
                if let Some(env_cmd) = env_lookup(var_name)
                    && !env_cmd.trim().is_empty()
                    && let Ok(inv) = build_configured_invocation(&env_cmd, &file_str)
                {
                    return Ok(inv);
                }
            }
            Ok(("xdg-open".to_owned(), vec![file_str]))
        }
    }
}

struct ExternalEditorSessionDeps {
    engine: CoreEngineActor,
    data_dir: PathBuf,
    os_kind: OsKind,
    configured_cmd: String,
    id: ClipItemId,
    toast_slot: PendingToastSlot,
    ui_tx: Sender<UiEvent>,
    ui_wakeup: UiWakeupSlot,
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
        os_kind,
        configured_cmd,
        id,
        toast_slot,
        ui_tx,
        ui_wakeup,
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
    if let Some(parent) = scratch_path.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        tracing::warn!(
            error = %err,
            "failed to create editor_scratch directory for external editor"
        );
        return;
    }

    let _cleanup_guard = ScratchFileGuard::new(scratch_path.clone());
    if let Err(err) = fs::write(&scratch_path, initial_text.as_bytes()) {
        tracing::warn!(
            item_id = id.0,
            error = %err,
            "failed to write temporary scratch file for external editor"
        );
        return;
    }

    let (program, args) =
        match build_external_editor_invocation(os_kind, &configured_cmd, &scratch_path, |key| {
            std::env::var(key).ok()
        }) {
            Ok(inv) => inv,
            Err(err) => {
                tracing::warn!(error = %err, "invalid external editor command configuration");
                return;
            }
        };

    match Command::new(&program).args(&args).status() {
        Ok(status) => {
            if !status.success() {
                tracing::warn!(
                    program = %program,
                    code = status.code(),
                    "external editor exited with non-zero status; ignoring scratch changes"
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
            return;
        }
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
    /// Launches an external text editor on a dedicated background worker thread for `id`,
    /// blocking that worker until the editor closes and writing any non-empty changes back
    /// into `derived_text` without touching original `RichText` or `NativeRaw` formats.
    pub fn open_in_external_editor(&self, id: ClipItemId) {
        let deps = ExternalEditorSessionDeps {
            engine: self.engine.clone(),
            data_dir: self.data_dir.clone(),
            os_kind: self.cached_capabilities.os_kind(),
            configured_cmd: self.snapshot_config().external_editor_command.clone(),
            id,
            toast_slot: Arc::clone(&self.pending_toast),
            ui_tx: self.ui_tx.clone(),
            ui_wakeup: Arc::clone(&self.ui_wakeup),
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
        let sample = Path::new("/tmp/editor_scratch/clip-7.rs");

        // Auto-injects `--wait` for VS Code, Zed, and Sublime Text when omitted.
        let (prog, args) = build_external_editor_invocation(
            OsKind::Windows,
            "\"C:\\Program Files\\Microsoft VS Code\\Code.exe\"",
            sample,
            |_| None,
        )
        .unwrap_or_default();
        assert_eq!(prog, "C:\\Program Files\\Microsoft VS Code\\Code.exe");
        assert_eq!(
            args,
            vec!["--wait".to_owned(), sample.to_string_lossy().into_owned()]
        );

        // Does not duplicate `--wait` when `-w` or `--wait` is already passed, and honors `{file}`.
        let (prog2, args2) = build_external_editor_invocation(
            OsKind::MacOs,
            "subl -w --new-window {file}",
            sample,
            |_| None,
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
            build_external_editor_invocation(OsKind::Linux, "zed", sample, |_| None)
                .unwrap_or_default();
        assert_eq!(prog3, "zed");
        assert_eq!(
            args3,
            vec!["--wait".to_owned(), sample.to_string_lossy().into_owned()]
        );
    }

    #[test]
    fn build_external_editor_invocation_resolves_os_defaults_and_linux_env_chain() {
        let sample = Path::new("/tmp/clip-1.txt");
        let expected_path = sample.to_string_lossy().into_owned();

        // Windows default -> notepad.exe <file>
        let win_def = build_external_editor_invocation(OsKind::Windows, "   ", sample, |_| None);
        assert_eq!(
            win_def,
            Ok(("notepad.exe".to_owned(), vec![expected_path.clone()]))
        );

        // macOS default -> open -W -t <file>
        let mac_def = build_external_editor_invocation(OsKind::MacOs, "", sample, |_| None);
        assert_eq!(
            mac_def,
            Ok((
                "open".to_owned(),
                vec!["-W".to_owned(), "-t".to_owned(), expected_path.clone()]
            ))
        );

        // Linux prefers VISUAL over EDITOR, and auto-completes `--wait` if VISUAL is `code`.
        let linux_visual =
            build_external_editor_invocation(OsKind::Linux, "", sample, |k| match k {
                "VISUAL" => Some("code".to_owned()),
                "EDITOR" => Some("nano".to_owned()),
                _ => None,
            });
        assert_eq!(
            linux_visual,
            Ok((
                "code".to_owned(),
                vec!["--wait".to_owned(), expected_path.clone()]
            ))
        );

        // Linux falls back to EDITOR when VISUAL is unset/blank.
        let linux_editor =
            build_external_editor_invocation(OsKind::Linux, "", sample, |k| match k {
                "VISUAL" => Some("   ".to_owned()),
                "EDITOR" => Some("nvim -u NONE".to_owned()),
                _ => None,
            });
        assert_eq!(
            linux_editor,
            Ok((
                "nvim".to_owned(),
                vec!["-u".to_owned(), "NONE".to_owned(), expected_path.clone()]
            ))
        );

        // Linux falls back to xdg-open when neither VISUAL nor EDITOR is set.
        let linux_fallback = build_external_editor_invocation(OsKind::Linux, "", sample, |_| None);
        assert_eq!(
            linux_fallback,
            Ok(("xdg-open".to_owned(), vec![expected_path]))
        );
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
        let os_kind = OsKind::from_std_env();
        let stub_cmd = match os_kind {
            OsKind::Windows => {
                format!(
                    "cmd.exe /d /c copy /y \"{}\" {{file}}",
                    fixture_path.display()
                )
            }
            OsKind::MacOs | OsKind::Linux => {
                format!("cp \"{}\" {{file}}", fixture_path.display())
            }
        };

        run_external_editor_session(ExternalEditorSessionDeps {
            engine: rt.engine.clone(),
            data_dir: dir.clone(),
            os_kind,
            configured_cmd: stub_cmd,
            id: item_id,
            toast_slot: Arc::clone(&rt.pending_toast),
            ui_tx: rt.ui_tx.clone(),
            ui_wakeup: Arc::clone(&rt.ui_wakeup),
        });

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
}
