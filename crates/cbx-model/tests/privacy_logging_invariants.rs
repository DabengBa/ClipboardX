//! Static privacy-logging invariants ensuring production `tracing::*` log invocations across the
//! workspace never emit plaintext window titles (`window_title` / `source_window_title`).

use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn find_tracing_window_title_leaks(source: &str) -> Vec<usize> {
    let mut leaks = Vec::new();
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        let starts_log = [
            "tracing::trace!",
            "tracing::debug!",
            "tracing::info!",
            "tracing::warn!",
            "tracing::error!",
        ]
        .iter()
        .any(|prefix| trimmed.contains(prefix));
        if starts_log {
            let start_line = i + 1;
            let mut stmt = String::new();
            let mut j = i;
            while j < lines.len() {
                stmt.push_str(lines[j]);
                stmt.push(' ');
                if lines[j].contains(");") {
                    break;
                }
                j += 1;
            }
            if stmt.contains("window_title") || stmt.contains("source_window_title") {
                leaks.push(start_line);
            }
            i = j + 1;
            continue;
        }
        i += 1;
    }
    leaks
}

#[test]
fn workspace_tracing_logs_never_emit_window_titles() {
    // Self-check that the scanner catches a synthetic leak.
    let synthetic = "tracing::debug!(title = ?source_window_title, \"captured\");\n";
    assert_eq!(find_tracing_window_title_leaks(synthetic), vec![1]);

    let root = workspace_root();
    let mut rs_files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut rs_files);

    let mut violations = Vec::new();
    for file in rs_files {
        if file
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "privacy_logging_invariants.rs")
        {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&file) else {
            continue;
        };
        for line_no in find_tracing_window_title_leaks(&raw) {
            let rel = file
                .strip_prefix(&root)
                .unwrap_or(&file)
                .to_string_lossy()
                .into_owned();
            violations.push(format!("{rel}:{line_no}"));
        }
    }

    assert!(
        violations.is_empty(),
        "tracing logs must never emit window_title / source_window_title: {violations:?}"
    );
}
