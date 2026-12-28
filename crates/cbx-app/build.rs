//! Build script embedding Windows executable metadata and application icon resources.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../assets/brand/clipboardx.ico");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    if target_os == "windows" && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Keep graphics libraries out of the eager import table for CPU-only sessions.
        println!("cargo:rustc-link-lib=delayimp");
        for dll in [
            "d3d11.dll",
            "dxgi.dll",
            "dcomp.dll",
            "dwrite.dll",
            "uiautomationcore.dll",
            "gdiplus.dll",
        ] {
            println!("cargo:rustc-link-arg-bin=clipboardx=/DELAYLOAD:{dll}");
        }
    }

    #[cfg(windows)]
    if target_os == "windows" {
        windows_icon::embed();
    }
    let _ = target_os;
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
