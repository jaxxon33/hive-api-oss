//! Validated SSH settings for the desktop daemon. Everything here ends up in
//! a fixed `ssh` argv, so values that could be read as options, or that carry
//! whitespace or control characters, are refused up front.

use std::path::PathBuf;

use crate::error::{Error, Res};

/// Where and as whom to reach the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopSettings {
    /// VM host name or address.
    pub host: String,
    /// Remote account whose forced command is `cu-exec --watch` (never `--owner` on buzz).
    pub user: String,
    /// Dedicated watch private key (absolute path); never an owner key on buzz.
    pub key: PathBuf,
    /// Pinned `known_hosts` file (absolute path).
    pub known_hosts: PathBuf,
}

fn name_ok(value: &str, extra: &[char], max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && !value.starts_with(['-', '.'])
        && value.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

fn path_ok(value: &str) -> bool {
    value.starts_with('/') && !value.contains(|c: char| c.is_control()) && !value.contains(' ')
}

impl DesktopSettings {
    /// Validate and build.
    pub fn new(host: &str, user: &str, key: PathBuf, known_hosts: PathBuf) -> Res<Self> {
        if !name_ok(host, &['.', '-'], 253) {
            return Err(Error::new("HIVE_DESKTOP_SSH_HOST must be a plain host name or address"));
        }
        if !name_ok(user, &['.', '-', '_'], 32) {
            return Err(Error::new("HIVE_DESKTOP_SSH_USER must be a plain account name"));
        }
        if !path_ok(&key.to_string_lossy()) {
            return Err(Error::new("HIVE_DESKTOP_SSH_KEY must be an absolute path without spaces"));
        }
        if !path_ok(&known_hosts.to_string_lossy()) {
            return Err(Error::new("HIVE_DESKTOP_KNOWN_HOSTS must be an absolute path without spaces"));
        }
        Ok(Self { host: host.to_string(), user: user.to_string(), key, known_hosts })
    }
}
