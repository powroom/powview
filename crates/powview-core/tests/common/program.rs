//! Programs that a test writes and then runs.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Writes the shell script `body` to the file `name` in `dir`, makes it executable and returns its
/// path.
///
/// Another process writes the file. The system refuses to run a file that is open for writing
/// ("Text file busy"), and a file that this process has open is also open for a moment in every
/// program that another test starts at the same time.
pub fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let file = dir.join(name);
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r##"printf '#!/bin/sh\n%s\n' "$2" > "$1" && chmod 755 "$1""##,
            "sh",
        ])
        .arg(&file)
        .arg(body)
        .status()
        .expect("the shell starts");
    assert!(status.success(), "the script is written: {status}");
    file
}
