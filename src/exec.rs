//! Allowlisted process execution (`exec.ts`): a fixed set of binaries, an
//! explicit argv, never a shell string.
//!
//! hive-api only needs `systemctl`; the callers build the argv themselves, so
//! nothing request-derived reaches a command line.

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

/// Binaries hive-api may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllowlistedBinary {
    /// `systemctl`, for agent unit state.
    Systemctl,
}

impl AllowlistedBinary {
    /// Resolve a binary name against the allowlist.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "systemctl" => Some(Self::Systemctl),
            _ => None,
        }
    }

    /// The name used in messages.
    pub fn name(self) -> &'static str {
        match self {
            Self::Systemctl => "systemctl",
        }
    }

    /// Candidate locations: absolute paths are tried when they exist, then the
    /// bare name via `PATH`.
    fn candidates(self) -> &'static [&'static str] {
        match self {
            Self::Systemctl => &["/usr/bin/systemctl", "systemctl"],
        }
    }

    fn resolve(self) -> String {
        for candidate in self.candidates() {
            if candidate.contains('/') && std::path::Path::new(candidate).exists() {
                return (*candidate).to_string();
            }
        }
        self.candidates()
            .iter()
            .find(|c| !c.contains('/'))
            .map_or_else(|| self.name().to_string(), |c| (*c).to_string())
    }
}

/// Result of a finished (or unspawnable) process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
    /// Exit code (1 when it could not be spawned or was signalled).
    pub code: i32,
}

/// Options for a run.
#[derive(Debug, Clone, Default)]
pub struct ExecOptions {
    /// Working directory.
    pub cwd: Option<std::path::PathBuf>,
    /// Timeout (default 30 s).
    pub timeout: Option<Duration>,
}

/// Run an allowlisted binary with an explicit argv. A binary that cannot be
/// spawned at all is a *result* (`code` 1, `stderr` "<name> unavailable: …"),
/// not a crash; a timeout kills the process and is an `Err`.
pub async fn exec_allowlisted(
    binary: AllowlistedBinary,
    args: &[&str],
    options: &ExecOptions,
) -> Result<ExecResult, String> {
    let timeout = options.timeout.unwrap_or(Duration::from_secs(30));
    let mut command = Command::new(binary.resolve());
    command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    if let Some(cwd) = &options.cwd {
        command.current_dir(cwd);
    }
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Ok(ExecResult {
                stdout: String::new(),
                stderr: format!("{} unavailable: {error}", binary.name()),
                code: 1,
            })
        }
    };
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(ExecResult {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            code: output.status.code().unwrap_or(1),
        }),
        Ok(Err(error)) => {
            Ok(ExecResult { stdout: String::new(), stderr: format!("{} unavailable: {error}", binary.name()), code: 1 })
        }
        Err(_) => Err(format!("{} timed out after {}ms", binary.name(), timeout.as_millis())),
    }
}

/// Like [`exec_allowlisted`] but a non-zero exit is an error:
/// `<binary> <first arg> failed (<code>): <detail>`.
pub async fn exec_allowlisted_ok(
    binary: AllowlistedBinary,
    args: &[&str],
    options: &ExecOptions,
) -> Result<String, String> {
    let result = exec_allowlisted(binary, args, options).await?;
    if result.code != 0 {
        let detail =
            if result.stderr.is_empty() { result.stdout.trim().to_string() } else { result.stderr.trim().to_string() };
        return Err(format!(
            "{} {} failed ({}): {}",
            binary.name(),
            args.first().copied().unwrap_or(""),
            result.code,
            if detail.is_empty() { "no output" } else { &detail }
        ));
    }
    Ok(result.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn missing_cwd() -> ExecOptions {
        ExecOptions {
            cwd: Some(std::path::PathBuf::from(format!("/tmp/hive-api-missing-exec-cwd-{}", std::process::id()))),
            timeout: None,
        }
    }

    #[test]
    fn only_allowlisted_names_resolve() {
        assert_eq!(AllowlistedBinary::from_name("systemctl"), Some(AllowlistedBinary::Systemctl));
        for name in ["sh", "bash", "rm", "curl", "docker", "nak", "/usr/bin/systemctl", ""] {
            assert_eq!(AllowlistedBinary::from_name(name), None, "{name}");
        }
    }

    #[tokio::test]
    async fn returns_an_unavailable_result_when_the_process_cannot_spawn() {
        let result =
            exec_allowlisted(AllowlistedBinary::Systemctl, &["--version"], &missing_cwd()).await.expect("result");
        assert_eq!(result.code, 1);
        assert_eq!(result.stdout, "");
        assert!(
            result.stderr.starts_with("systemctl unavailable: ") && result.stderr.contains("No such file"),
            "{}",
            result.stderr
        );
    }

    #[tokio::test]
    async fn turns_the_unavailable_result_into_a_readable_ok_helper_error() {
        let error =
            exec_allowlisted_ok(AllowlistedBinary::Systemctl, &["--version"], &missing_cwd()).await.expect_err("error");
        assert!(error.starts_with("systemctl --version failed (1): systemctl unavailable: "), "{error}");
    }
}
