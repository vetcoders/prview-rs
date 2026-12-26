//! Executable script fixtures that are safe to run while other tests fork.

use std::path::Path;
use std::process::Command;

/// Write `script` to `path` and make it executable.
///
/// A child process does the writing. If the test process held the file open
/// for writing, a parallel test could fork at that moment and its child would
/// keep the descriptor until exec. Running the script would then fail with
/// ETXTBSY ("Text file busy").
pub fn write_executable(path: &Path, script: &str) {
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s' \"$2\" > \"$1\" && chmod 755 \"$1\"",
            "write-executable",
        ])
        .arg(path)
        .arg(script)
        .status()
        .expect("run fixture writer");
    assert!(status.success(), "write executable fixture {path:?}");
}
