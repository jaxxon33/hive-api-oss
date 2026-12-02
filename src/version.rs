//! `GET /api/version`: `{version, commit}`. The version is the crate version.
//! The commit is stamped at build time (`HIVE_API_COMMIT`), else read from a
//! `.deployed_commit` file next to the binary, else empty.

use std::path::Path;

use serde::Serialize;

/// Name of the deploy-time stamp file next to the binary.
pub const COMMIT_FILE: &str = ".deployed_commit";

/// The `/api/version` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VersionInfo {
    /// Crate version.
    pub version: String,
    /// Deployed commit, or empty.
    pub commit: String,
}

/// Resolve the commit: the build stamp wins, then the file in `dir`.
pub fn resolve_commit(stamp: Option<&str>, dir: Option<&Path>) -> String {
    if let Some(stamp) = stamp.map(str::trim).filter(|s| !s.is_empty()) {
        return stamp.to_string();
    }
    dir.and_then(|dir| std::fs::read_to_string(dir.join(COMMIT_FILE)).ok())
        .map(|text| text.trim().to_string())
        .unwrap_or_default()
}

/// The running binary's version info.
pub fn current() -> VersionInfo {
    let exe_dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    VersionInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        commit: resolve_commit(option_env!("HIVE_API_COMMIT"), exe_dir.as_deref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_wins_then_file_then_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(resolve_commit(None, Some(dir.path())), "");
        std::fs::write(dir.path().join(COMMIT_FILE), "abc123\n").expect("write");
        assert_eq!(resolve_commit(None, Some(dir.path())), "abc123");
        assert_eq!(resolve_commit(Some(" "), Some(dir.path())), "abc123");
        assert_eq!(resolve_commit(Some("deadbeef"), Some(dir.path())), "deadbeef");
        assert_eq!(resolve_commit(None, None), "");
    }

    #[test]
    fn version_is_the_crate_version() {
        assert_eq!(current().version, env!("CARGO_PKG_VERSION"));
    }
}
