//! Manual browser builds share Makepad resources and notices with the native GUI.
use super::{stage_notices, stage_resources};
use crate::{
    common::*,
    cross_tools::{shell, wrapper},
    notices,
};
use anyhow::{Context, Result, ensure};
use std::{env, fs, path::Path, process::Command};
use walkdir::WalkDir;

pub(super) const PACKAGE: &str = "psess-gui-web";
const TARGET: &str = "wasm32-wasip1";

/// Select Zig's WASI libc without requiring a separate WASI SDK.
fn configure(command: &mut Command) -> Result<()> {
    ensure!(cfg!(unix), "build-web requires a Unix build host");
    require_zig()?;
    let zig = which::which(env::var_os("ZIG").unwrap_or_else(|| "zig".into()))?.canonicalize()?;
    let zig_path = shell(&zig)?;
    let work = root()?.join(".dev/build/web-tools");
    // cc-rs passes LLVM's spelling; Zig 0.15 uses wasm32-wasi for preview 1.
    let cc = wrapper(
        &work,
        "wasip1-cc",
        &format!(
            "for arg do\n  shift\n  case \"$arg\" in --target=wasm32-wasip1) arg=--target=wasm32-wasi;; esac\n  set -- \"$@\" \"$arg\"\ndone\nexec {zig_path} cc -target wasm32-wasi \"$@\""
        ),
    )?;
    let ar = wrapper(&work, "wasip1-ar", &format!("exec {zig_path} ar \"$@\""))?;
    command
        .env("ZIG", zig)
        .env("CC_wasm32_wasip1", cc)
        .env("AR_wasm32_wasip1", ar);
    Ok(())
}

pub fn build_web(args: &[String]) -> Result<()> {
    ensure!(args.is_empty(), "Usage: cargo xtask build-web");
    let mut cargo = command(cargo())?;
    configure(&mut cargo)?;
    run(cargo.args([
        "build",
        "--locked",
        "--release",
        "--target",
        TARGET,
        "-p",
        PACKAGE,
        "--lib",
    ]))?;
    let metadata = notices::cargo_metadata(TARGET)?;
    let dependencies = notices::dependency_closure(&metadata, PACKAGE)?;
    let bridge = dependencies
        .iter()
        .find(|package| package["name"] == "makepad-wasm-bridge")
        .context("Missing makepad-wasm-bridge dependency")?;
    let bridge = Path::new(
        bridge["manifest_path"]
            .as_str()
            .context("Missing makepad-wasm-bridge manifest path")?,
    )
    .parent()
    .context("makepad-wasm-bridge manifest has no parent")?;

    let output = web_output()?;
    let temporary = tempfile::tempdir_in(output.parent().context("Missing web build directory")?)?;
    let stage = temporary.path().join("web");
    let workspace = root()?;
    let page = workspace.join("packages/browser/web");
    let platform = workspace.join("packages/gui-platform/vendor/makepad-platform/src/os/web");
    copy_tree(
        &target_root()?
            .join(TARGET)
            .join("release/psess_gui_web.wasm"),
        &stage.join("app.wasm"),
    )?;
    chmod(&stage.join("app.wasm"), 0o644)?;
    for file in ["index.html", "boot.js"] {
        copy_tree(&page.join(file), &stage.join(file))?;
    }
    for file in ["web.js", "web_gl.js", "web_worker.js"] {
        copy_tree(
            &platform.join(file),
            &stage.join("makepad_platform").join(file),
        )?;
    }
    copy_tree(
        &platform.join("full_canvas.css"),
        &stage.join("full_canvas.css"),
    )?;
    copy_tree(
        &bridge.join("src/wasm_bridge.js"),
        &stage.join("makepad_wasm_bridge/wasm_bridge.js"),
    )?;
    let packaged = stage_resources(&metadata, PACKAGE, &stage)?;
    stage_notices(&metadata, &packaged, "web", &stage, "")?;
    precompress(&stage)?;
    remove_if_exists(&output)?;
    fs::rename(stage, &output)?;
    println!("{}", output.display());
    Ok(())
}

/// The daemon serves `.gz` files directly or decodes them for clients without gzip.
/// Keep only one copy of large assets and leave license and notice texts readable.
fn precompress(stage: &Path) -> Result<()> {
    use flate2::{Compression, write::GzEncoder};
    for entry in WalkDir::new(stage).sort_by_file_name() {
        let entry = entry?;
        let path = entry.path();
        let compressible = matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("wasm" | "js" | "css" | "html" | "json" | "ttf" | "otf" | "svg")
        );
        if !entry.file_type().is_file() || !compressible || entry.metadata()?.len() < 16 * 1024 {
            continue;
        }
        let mut gzip = path.as_os_str().to_owned();
        gzip.push(".gz");
        let mut encoder = GzEncoder::new(
            fs::File::create(&gzip).with_context(|| format!("create {gzip:?}"))?,
            Compression::best(),
        );
        std::io::copy(&mut fs::File::open(path)?, &mut encoder)?;
        encoder.finish()?;
        chmod(Path::new(&gzip), 0o644)?;
        fs::remove_file(path)?;
    }
    Ok(())
}
