//! Copies the web client build into `OUT_DIR/assets`, where `rust-embed` reads it.
//!
//! Vite writes the client to `dist/spa` (`bun run build:client`). Without a
//! build there the binary embeds the placeholder page in `assets/` and Cargo
//! prints a warning, so `cargo build` and `cargo test` need no client toolchain.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo::rerun-if-changed=assets");
    println!("cargo::rerun-if-changed=../../dist/spa");

    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("assets");
    let built = manifest.join("../../dist/spa");
    let source = if built.join("index.html").is_file() {
        built
    } else {
        println!(
            "cargo::warning=dist/spa has no web client build, so this binary serves a placeholder page. Run `bun run build:client` first to embed the client."
        );
        manifest.join("assets")
    };

    if out.exists() {
        fs::remove_dir_all(&out).expect("remove the previous embedded assets");
    }
    copy_tree(&source, &out).expect("copy the assets to embed");
}

/// Copies every file under `from` to `to`, creating directories as needed.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}
