//! Build script embedding Windows executable metadata and preserving the `mi_collect` symbol
//! export on the `clipboardx` GUI binary so release dead-stripping and symbol stripping never
//! break runtime allocator reclamation probes across macOS, Linux, and Windows.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../assets/brand/clipboardx.ico");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let gui_enabled = std::env::var_os("CARGO_FEATURE_GUI").is_some();

    if gui_enabled {
        emit_mimalloc_collect_export_args(&target_os, &target_env);
    }

    #[cfg(windows)]
    if target_os == "windows" {
        windows_icon::embed();
    }
}

fn emit_mimalloc_collect_export_args(target_os: &str, target_env: &str) {
    match target_os {
        "macos" => {
            // Prevent Apple ld64/ld_prime `-dead_strip` from discarding unreferenced `mi_collect`
            // from `libmimalloc.a` and keep it in the dynamic export trie for `dlsym(RTLD_DEFAULT)`.
            println!("cargo:rustc-link-arg-bin=clipboardx=-Wl,-u,_mi_collect");
            println!("cargo:rustc-link-arg-bin=clipboardx=-Wl,-export_dynamic");
        }
        "linux" => {
            // Keep `mi_collect` alive across `--gc-sections` and export only that symbol into
            // `.dynsym` for `dlsym(RTLD_DEFAULT)` without bloating the full dynamic symbol table.
            println!("cargo:rustc-link-arg-bin=clipboardx=-Wl,--undefined=mi_collect");
            println!("cargo:rustc-link-arg-bin=clipboardx=-Wl,--export-dynamic-symbol=mi_collect");
        }
        "windows" if target_env == "msvc" => {
            println!("cargo:rustc-link-arg-bin=clipboardx=/INCLUDE:mi_collect");
            println!("cargo:rustc-link-arg-bin=clipboardx=/EXPORT:mi_collect");
        }
        _ => {}
    }
}

#[cfg(windows)]
mod windows_icon {
    use std::env;
    use std::path::PathBuf;

    pub fn embed() {
        let Some(manifest_dir) = env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from) else {
            return;
        };
        let brand_ico = manifest_dir
            .join("..")
            .join("..")
            .join("assets")
            .join("brand")
            .join("clipboardx.ico");
        if !brand_ico.exists() {
            return;
        }

        let mut res = winresource::WindowsResource::new();
        res.set_icon(brand_ico.to_string_lossy().as_ref());
        res.set("ProductName", "ClipboardX");
        res.set("FileDescription", "ClipboardX");
        res.set("LegalCopyright", "Copyright (c) ClipboardX Contributors");
        let _ = res.compile();
    }
}
