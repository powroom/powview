//! Copies the web client build into `OUT_DIR/assets`, where `rust-embed` reads it.
//!
//! The SPA is built by Vite (`bun run build:client`) into `dist/spa`. A checkout that has not
//! built it yet falls back to the checked-in `assets/` placeholder, so plain `cargo build` and
//! `cargo test` keep working without Bun. Rebuild the crate after a new client build; the hashed
//! asset names change with every build, and the `rerun-if-changed` lines below make Cargo notice.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=../../dist/spa");
    println!("cargo:rerun-if-changed=../../dist/spa/index.html");

    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("assets");
    let built = manifest.join("../../dist/spa");
    let placeholder = manifest.join("assets");
    let source = if built.join("index.html").is_file() {
        built
    } else {
        placeholder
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
