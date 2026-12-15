//! `cargo xtask` = nice-plug-xtask плюс одна правка для macOS.
//!
//! nice-plug-xtask 0.1.1 пишет в `Info.plist` бандлов фиксированную версию
//! `1.0.0` (настройки для неё нет). После `bundle` подставляем версию пакета из
//! корневого `Cargo.toml` и заново подписываем бандл ad-hoc, как это делает
//! сам xtask: правка `Info.plist` сломала бы его подпись.

use std::path::Path;
use std::process::Command;

fn main() -> nice_plug_xtask::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    nice_plug_xtask::main_with_args("cargo xtask", args.clone())?;
    // main_with_args уже перешёл в корень workspace.
    if cfg!(target_os = "macos") && args.first().is_some_and(|c| c.starts_with("bundle")) {
        if let Err(err) = stamp_bundle_versions() {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    }
    Ok(())
}

fn stamp_bundle_versions() -> Result<(), String> {
    let manifest = std::fs::read_to_string("Cargo.toml").map_err(|e| format!("Cargo.toml: {e}"))?;
    let version = package_version(&manifest).ok_or("no [package] version in Cargo.toml")?;
    let target = std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "target".to_string());
    let bundled = Path::new(&target).join("bundled");
    let entries = std::fs::read_dir(&bundled).map_err(|e| format!("{}: {e}", bundled.display()))?;
    for entry in entries.flatten() {
        let bundle = entry.path();
        let is_plugin = matches!(
            bundle.extension().and_then(|e| e.to_str()),
            Some("vst3" | "clap")
        );
        let plist = bundle.join("Contents/Info.plist");
        if !is_plugin || !plist.is_file() {
            continue;
        }
        for key in ["CFBundleShortVersionString", "CFBundleVersion"] {
            run(Command::new("plutil")
                .args(["-replace", key, "-string", &version])
                .arg(&plist))?;
        }
        run(Command::new("codesign")
            .args(["-f", "-s", "-"])
            .arg(&bundle))?;
        println!("Set version {version} in '{}'", bundle.display());
    }
    Ok(())
}

/// `version = "…"` из секции `[package]`.
fn package_version(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_package = line == "[package]";
        } else if in_package {
            if let Some(rest) = line.strip_prefix("version") {
                let value = rest.trim_start().strip_prefix('=')?.trim();
                return Some(value.trim_matches('"').to_string());
            }
        }
    }
    None
}

fn run(cmd: &mut Command) -> Result<(), String> {
    let status = cmd.status().map_err(|e| format!("{cmd:?}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{cmd:?} failed: {status}"))
    }
}
