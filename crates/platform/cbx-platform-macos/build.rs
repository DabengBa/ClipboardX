//! Prepare the template once so status item creation needs no runtime image decoder.
use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = "../../../assets/brand/tray_icon_macos_template_44.png";
    println!("cargo:rerun-if-changed={path}");
    let template = image::load_from_memory(&fs::read(path)?)?.into_rgba8();
    if template.dimensions() != (44, 44) {
        return Err("unexpected status item template dimensions".into());
    }
    // A black mask has identical straight and premultiplied RGB values.
    if template
        .pixels()
        .any(|p| p[0] != 0 || p[1] != 0 || p[2] != 0)
    {
        return Err("status item template must be a black alpha mask".into());
    }
    let out = PathBuf::from(env::var("OUT_DIR")?);
    fs::write(out.join("tray.rgba"), template.as_raw())?;
    Ok(())
}
