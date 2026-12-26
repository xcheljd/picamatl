//! Shared by the integration tests that render.

use std::process::Command;

/// `name` when it runs. `None` skips the caller's render half on a developer
/// machine; under `CI` a missing tool fails instead, so a skipped check can
/// never report as a pass there.
pub fn tool(name: &str, version_flag: &str) -> Option<String> {
    if Command::new(name).arg(version_flag).output().is_ok() {
        return Some(name.to_string());
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "`{name}` must be installed in CI: this test checks nothing without it"
    );
    eprintln!("skipping: `{name}` not on PATH");
    None
}
