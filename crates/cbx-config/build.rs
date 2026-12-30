//! Compile the bundled locale subset into one relocation-free UTF-8 catalog.
#![forbid(unsafe_code)]

use std::{collections::BTreeMap, env, error::Error, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../../locales");
    let load = |name: &str| {
        let path = root.join(name);
        println!("cargo:rerun-if-changed={}", path.display());
        parse_locale_yaml(&fs::read_to_string(path)?)
    };
    let zh = load("zh-CN.yml")?;
    let en = load("en-US.yml")?;
    if zh.is_empty() || zh.keys().ne(en.keys()) {
        return Err("locale keys must be nonempty and symmetric".into());
    }

    let mut data = String::new();
    let mut rows = Vec::with_capacity(zh.len());
    for ((key, chinese), english) in zh.into_iter().zip(en.into_values()) {
        let start = u32::try_from(data.len())?;
        data.push_str(&key);
        let cn = u32::try_from(data.len())?;
        data.push_str(&chinese);
        let us = u32::try_from(data.len())?;
        data.push_str(&english);
        rows.push([start, cn, us, u32::try_from(data.len())?]);
    }
    let out = PathBuf::from(env::var("OUT_DIR")?);
    fs::write(out.join("catalog.txt"), data)?;
    fs::write(out.join("offsets.rs"), format!("&{rows:?}"))?;
    Ok(())
}

fn parse_locale_yaml(yaml: &str) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
    let mut entries = BTreeMap::new();
    let mut stack: Vec<(usize, &str)> = Vec::new();

    for raw_line in yaml.lines() {
        let trimmed_end = raw_line.trim_end();
        let trimmed = trimmed_end.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = trimmed_end.len() - trimmed.len();
        let Some((key_part, val_part)) = trimmed.split_once(':') else {
            return Err(format!("invalid locale row: {trimmed}").into());
        };
        let key_seg = key_part.trim();
        while stack.last().is_some_and(|(d, _)| *d >= indent) {
            stack.pop();
        }
        let val = val_part.trim();
        if val.is_empty() {
            stack.push((indent, key_seg));
            continue;
        }

        let mut full_key = String::with_capacity(48);
        for (_, seg) in &stack {
            full_key.push_str(seg);
            full_key.push('.');
        }
        full_key.push_str(key_seg);

        let value = if let Some(inner) = val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            unescape_double_quoted(inner)
        } else if let Some(inner) = val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
            inner.replace("''", "'")
        } else {
            val.to_owned()
        };
        if entries.insert(full_key.clone(), value).is_some() {
            return Err(format!("duplicate locale key: {full_key}").into());
        }
    }
    Ok(entries)
}

fn unescape_double_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}
