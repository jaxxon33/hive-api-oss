//! systemd user units: state probes and agent restarts. Behind a trait so the
//! tests can prove exactly which commands would run (and that refused
//! requests run none).

use std::time::Duration;

use futures_util::future::BoxFuture;

use crate::exec::{exec_allowlisted_ok, AllowlistedBinary, ExecOptions};

/// How long a restart may take before hive-api stops waiting (buzz-acp's stop
/// timeout is systemd's default 90 s).
pub const RESTART_TIMEOUT: Duration = Duration::from_secs(120);

/// The two systemd calls hive-api makes about agent units.
pub trait UnitControl: Send + Sync {
    /// `systemctl --user show <unit>` with the properties
    /// [`crate::agents`] parses.
    fn show<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<String, String>>;
    /// `systemctl --user restart <unit>`.
    fn restart<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), String>>;
}

/// The real thing: the allowlisted `systemctl --user`, fixed argv.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemctlUser;

impl UnitControl for SystemctlUser {
    fn show<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            exec_allowlisted_ok(
                AllowlistedBinary::Systemctl,
                &[
                    "--user",
                    "show",
                    unit,
                    "-p",
                    "LoadState",
                    "-p",
                    "UnitFileState",
                    "-p",
                    "ActiveState",
                    "-p",
                    "SubState",
                    "-p",
                    "MainPID",
                ],
                &ExecOptions::default(),
            )
            .await
        })
    }

    fn restart<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let options = ExecOptions { cwd: None, timeout: Some(RESTART_TIMEOUT) };
            exec_allowlisted_ok(AllowlistedBinary::Systemctl, &["--user", "restart", unit], &options).await.map(|_| ())
        })
    }
}
