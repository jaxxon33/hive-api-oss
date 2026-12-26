//! Explicit inventory and bounded, cached SSH probes for recurring agent jobs.
use base64::Engine;
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    path::Path,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, process::Command, sync::Mutex};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
/// One trusted server-side job definition.
pub struct JobDefinition {
    /// Stable public identity.
    pub id: String,
    /// Display name.
    pub name: String,
    /// SSH config host alias or user at host.
    pub host: String,
    /// Execute the fixed systemd probe on the API host without loopback SSH.
    #[serde(default)]
    pub local: bool,
    /// Human-readable schedule, including timezone.
    pub schedule: String,
    /// Scheduler adapter.
    pub kind: String,
    /// Timer, launchd label, or CCTV bridge identity.
    pub unit: String,
    /// Optional second trigger, observation-only.
    #[serde(default)]
    pub trigger: Option<String>,
    #[serde(default)]
    /// Absolute bridge directory for app jobs.
    pub path: Option<String>,
    #[serde(default = "yes")]
    /// Use the systemd user manager.
    pub user: bool,
    #[serde(default = "yes")]
    /// Whether owner controls are offered.
    pub controllable: bool,
}
fn yes() -> bool {
    true
}
fn token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-@".contains(&c))
}

/// Validate the entire explicit inventory before enabling any job.
pub fn parse_inventory(bytes: &[u8]) -> anyhow::Result<Vec<JobDefinition>> {
    let jobs: Vec<JobDefinition> = serde_json::from_slice(bytes)?;
    anyhow::ensure!(jobs.len() <= 64, "at most 64 jobs are allowed");
    let mut ids = HashSet::new();
    for j in &jobs {
        anyhow::ensure!(!j.local || j.kind == "systemd", "local execution is limited to systemd jobs");
        anyhow::ensure!(
            j.trigger
                .as_deref()
                .is_none_or(|t| token(t) && t.ends_with(".path") && j.kind == "systemd" && !j.controllable),
            "additional triggers are observation-only systemd paths"
        );
        anyhow::ensure!(
            token(&j.id) && token(&j.host) && token(&j.unit) && ids.insert(j.id.clone()),
            "invalid or duplicate job identity"
        );
        anyhow::ensure!(!j.name.is_empty() && j.name.len() <= 150 && j.schedule.len() <= 300, "invalid job label");
        anyhow::ensure!(matches!(j.kind.as_str(), "systemd" | "launchd" | "cctv"), "unknown scheduler");
        anyhow::ensure!(j.kind != "systemd" || j.unit.ends_with(".timer"), "only timers can be controlled");
        anyhow::ensure!(
            j.kind != "cctv"
                || (matches!(j.unit.as_str(), "stills" | "night-alerts")
                    && j.path.as_deref().is_some_and(|p| Path::new(p).is_absolute())),
            "invalid CCTV bridge"
        );
        anyhow::ensure!(
            j.kind != "launchd" || !j.controllable || j.path.as_deref().is_some_and(|p| Path::new(p).is_absolute()),
            "launchd controls require a pause bridge"
        );
    }
    Ok(jobs)
}

#[derive(Clone, Default)]
/// Cached inventory and serialized schedule controls.
pub struct JobsService {
    jobs: Arc<Vec<JobDefinition>>,
    // A single lock serializes reads/controls, so a read started before a pause
    // can never repopulate the cache after the pause has completed.
    cache: Arc<Mutex<Option<(Instant, Value)>>>,
}
impl JobsService {
    /// Read and validate an external inventory at startup.
    pub fn from_file(path: &Path) -> anyhow::Result<Self> {
        anyhow::ensure!(path.is_absolute(), "jobs inventory path must be absolute");
        let jobs = parse_inventory(&std::fs::read(path)?)?;
        Ok(Self { jobs: Arc::new(jobs), ..Self::default() })
    }
    async fn probe(job: &JobDefinition, enabled: Option<bool>) -> Result<Value, String> {
        let encoded = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_vec(&json!({"job":job,"enabled":enabled})).map_err(|_| "Invalid job")?);
        let mut command = if job.local {
            let mut command = Command::new("/usr/bin/python3");
            command.args(["-", &encoded]);
            command
        } else {
            let mut command = Command::new("/usr/bin/ssh");
            command.args([
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "LogLevel=ERROR",
                "--",
                &job.host,
                "python3",
                "-",
                &encoded,
            ]);
            command
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "Job host is unavailable")?;
        let operation = async {
            let mut input = child.stdin.take().ok_or("Job host is unavailable")?;
            input.write_all(include_bytes!("jobs_probe.py")).await.map_err(|_| "Job host is unavailable")?;
            drop(input);
            let output = child.wait_with_output().await.map_err(|_| "Job host is unavailable")?;
            if !output.status.success() || output.stdout.len() > 16_384 {
                return Err("Job host is unavailable");
            }
            let result: Value =
                serde_json::from_slice(&output.stdout).map_err(|_| "Job host sent an unreadable status")?;
            if result["ok"] != true {
                return Err("Host could not confirm job state. Refresh before retrying a change.");
            }
            Ok(result)
        };
        tokio::time::timeout(Duration::from_secs(20), operation)
            .await
            .map_err(|_| "Job host timed out; change outcome is unknown")?
            .map_err(str::to_owned)
    }
    async fn collect(&self) -> Value {
        let mut probes = stream::iter(self.jobs.iter().cloned()).map(|job| async move {
            let state = Self::probe(&job, None).await;
            let mut row = json!({"id":job.id,"name":job.name,"host":job.host,"schedule":job.schedule,"controllable":job.controllable,
                "enabled":null,"result":"unknown","lastRunAt":null,"nextRunAt":null,"error":null});
            match state {
                Ok(observed) => { for field in ["enabled", "result", "lastRunAt", "nextRunAt", "schedule"] {
                    if !observed[field].is_null() { row[field] = observed[field].clone(); }
                } }
                Err(message) => row["error"] = json!(message),
            }
            row
        }).buffer_unordered(6);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
        let mut jobs = Vec::new();
        while let Ok(Some(row)) = tokio::time::timeout_at(deadline, probes.next()).await {
            jobs.push(row);
        }
        for job in self.jobs.iter() {
            if !jobs.iter().any(|row| row["id"] == job.id) {
                jobs.push(json!({"id":job.id,"name":job.name,"host":job.host,"schedule":job.schedule,"controllable":job.controllable,
                    "enabled":null,"result":"unknown","lastRunAt":null,"nextRunAt":null,"error":"Host status deadline exceeded"}));
            }
        }
        jobs.sort_by_key(|j| {
            (
                j["result"] != "failed",
                j["host"].as_str().unwrap_or("").to_owned(),
                j["name"].as_str().unwrap_or("").to_owned(),
            )
        });
        json!({"configured":!self.jobs.is_empty(),"collectedAt":crate::jstime::iso_ms(crate::jstime::now_ms()),"jobs":jobs})
    }
    /// Shared thirty-second snapshot with unknown state for failed probes.
    pub async fn snapshot(&self) -> Value {
        let mut cache = self.cache.lock().await;
        if let Some((at, value)) = &*cache {
            if at.elapsed() < Duration::from_secs(30) {
                return value.clone();
            }
        }
        let value = self.collect().await;
        *cache = Some((Instant::now(), value.clone()));
        value
    }
    /// Change one allowlisted schedule and require host confirmation.
    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Result<Value, (u16, String)> {
        let job = self.jobs.iter().find(|j| j.id == id).ok_or((404, "Unknown job".to_owned()))?;
        if !job.controllable {
            return Err((403, "This job is view-only".to_owned()));
        }
        let mut cache = self.cache.lock().await;
        // Clear before the attempt: an SSH timeout may have applied the change.
        *cache = None;
        let observed = Self::probe(job, Some(enabled)).await.map_err(|e| (502, e))?;
        if observed["enabled"].as_bool() != Some(enabled) {
            return Err((502, "Host did not confirm the schedule change".to_owned()));
        }
        Ok(json!({"ok":true,"id":id,"enabled":enabled}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_rejects_injection_duplicates_and_service_controls() {
        let base = json!({"id":"health","name":"Health","host":"gx10","kind":"systemd","unit":"health.timer","schedule":"Every minute"});
        assert!(parse_inventory(&serde_json::to_vec(&vec![base.clone()]).unwrap()).is_ok());
        for (key, bad) in [
            ("host", "-oProxyCommand=bad"),
            ("unit", "x;reboot.timer"),
            ("unit", "health.service"),
            ("id", "../x"),
            ("kind", "shell"),
        ] {
            let mut j = base.clone();
            j[key] = json!(bad);
            assert!(parse_inventory(&serde_json::to_vec(&vec![j]).unwrap()).is_err());
        }
        assert!(parse_inventory(&serde_json::to_vec(&vec![base.clone(), base]).unwrap()).is_err());
    }
    #[test]
    fn example_inventory_is_valid_and_local_jobs_stay_on_systemd() {
        let jobs = parse_inventory(include_bytes!("../deploy/jobs.example.json")).unwrap();
        assert_eq!(jobs.len(), 3);
        let invalid = json!([{"id":"test","name":"Test","host":"workstation.example","schedule":"test","kind":"launchd","unit":"test","local":true,"controllable":false}]);
        assert!(parse_inventory(&serde_json::to_vec(&invalid).unwrap()).is_err());
    }
    #[tokio::test]
    async fn local_probe_executes_without_an_ssh_host() {
        let job: JobDefinition = serde_json::from_value(json!({"id":"test","name":"Test","host":"intentionally-no-ssh-target","schedule":"test","kind":"systemd","unit":"hive-jobs-uninstalled-test.timer","local":true})).unwrap();
        let result = JobsService::probe(&job, None).await.unwrap_err();
        assert!(result.starts_with("Host could not confirm job state"), "{result}");
    }
    #[tokio::test]
    async fn disabled_registry_is_explicit_and_unknown_controls_fail() {
        let jobs = JobsService::default();
        let snapshot = jobs.snapshot().await;
        assert_eq!(snapshot["configured"], false);
        assert_eq!(snapshot["jobs"], json!([]));
        assert_eq!(jobs.set_enabled("not-listed", false).await.unwrap_err().0, 404);
    }
}
