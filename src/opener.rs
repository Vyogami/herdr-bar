//! Open the bar's popup through Herdr: what the `open` action runs.
//!
//! Herdr starts manifest commands without a shell, and Windows has no `sh`,
//! so the CLI call lives in the binary and one action works on every platform.

/// The Herdr binary to shell out to.
///
/// HERDR_BIN_PATH can outlive the binary it names -- upgrading Herdr under a
/// running server leaves the old path dangling -- so an unusable value falls
/// back to whatever `herdr` resolves to on PATH.
pub fn herdr_bin() -> String {
    if let Some(candidate) = std::env::var_os("HERDR_BIN_PATH") {
        if !candidate.is_empty() && is_executable_file(std::path::Path::new(&candidate)) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "herdr".into()
}

#[cfg(unix)]
pub fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(meta) = std::fs::metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(windows)]
pub fn is_executable_file(path: &std::path::Path) -> bool {
    // os.access(X_OK) on Windows only checks that the file exists.
    std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

pub fn open_bar() -> i32 {
    let mut client = crate::client::HerdrClient::from_env();
    match client.open_plugin_pane("herdr-bar", "bar", "popup") {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("herdr-bar: {}", error);
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{env_lock, EnvVars};

    #[test]
    fn stale_bin_path_falls_back_to_path() {
        let _env = env_lock();
        let mut vars = EnvVars::new();
        vars.set("HERDR_BIN_PATH", "/nonexistent/herdr");
        assert_eq!(herdr_bin(), "herdr");
    }
}
