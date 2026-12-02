//! `GET /api/agents`: the agent roster with systemd state (`agents.ts`,
//! `agent-env.ts`, `agent-provider.ts`, `codex-config.ts`; read paths only).
//!
//! Agent env files are only ever read. systemd state comes from the
//! allowlisted `systemctl --user show` call. Pubkeys come from
//! `BUZZ_ACP_PUBKEY`, or are derived in-process from `BUZZ_PRIVATE_KEY`
//! (buzz-ui shelled out to `nak` for that); no key material leaves this module.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use serde::Serialize;

use crate::config::Config;
use crate::db::load::{parse_profile_labels, Labels};
use crate::db::RelayData;
use crate::env_file::parse_env_file;
use crate::error::{Error, Res};
use crate::hex_id::is_hex64;
use crate::units::UnitControl;

const ARCHIVED_KEY: &str = "BUZZ_UI_ARCHIVED";
/// Where OpenRouter-backed agents point when nothing else is set.
pub const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const PREFERRED_ORDER: [&str; 5] = ["codex", "cursor", "bumble", "fizz", "honey"];

/// The agent's ACP backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum AgentBackend {
    /// buzz-agent.
    #[serde(rename = "buzz-agent")]
    BuzzAgent,
    /// cursor-agent.
    #[serde(rename = "cursor-agent")]
    CursorAgent,
    /// codex-acp.
    #[serde(rename = "codex-acp")]
    CodexAcp,
    /// claude-agent-acp.
    #[serde(rename = "claude-acp")]
    ClaudeAcp,
    /// omp.
    #[serde(rename = "omp")]
    Omp,
    /// Unrecognised command.
    #[serde(rename = "unknown")]
    Unknown,
}

/// Operator-facing provider for buzz-agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BuzzAgentProvider {
    /// Local OpenAI-compatible server.
    Local,
    /// OpenRouter.
    Openrouter,
}

/// Who an agent responds to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RespondTo {
    /// Only the owner.
    #[serde(rename = "owner-only")]
    OwnerOnly,
    /// A list of pubkeys.
    #[serde(rename = "allowlist")]
    Allowlist,
    /// Anyone.
    #[serde(rename = "anyone")]
    Anyone,
    /// Nobody.
    #[serde(rename = "nobody")]
    Nobody,
}

/// The `AgentStatus` shape of `listAgentStatuses()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatus {
    /// Archived flag.
    pub archived: bool,
    /// Agent name.
    pub name: String,
    /// Display name.
    pub display_name: String,
    /// systemd unit: `buzz-isolated-<name>` when that sealed unit is
    /// installed and in use, else `buzz-acp@<name>`.
    pub unit: String,
    /// The owner may restart it from Hive: not archived, and its unit is
    /// loaded and enabled (disabled agents stay off).
    pub restartable: bool,
    /// Pubkey (empty when unknown).
    pub pubkey: String,
    /// Relay profile name.
    pub profile_name: Option<String>,
    /// Backend.
    pub backend: AgentBackend,
    /// systemd ActiveState.
    pub active_state: String,
    /// systemd SubState (or the error message).
    pub sub_state: String,
    /// Main PID.
    pub main_pid: Option<u32>,
    /// `activeState == "active"`.
    pub is_active: bool,
    /// Model id.
    pub model: String,
    /// Whether the model can be edited.
    pub model_editable: bool,
    /// buzz-agent provider.
    pub provider: Option<BuzzAgentProvider>,
    /// Whether the provider can be edited.
    pub provider_editable: bool,
    /// An OpenRouter key is configured.
    pub has_api_key: bool,
    /// Provider base URL.
    pub base_url: String,
    /// Response policy.
    pub respond_to: RespondTo,
    /// Allowlisted pubkeys.
    pub respond_to_allowlist: Vec<String>,
}

type Vars = BTreeMap<String, String>;

fn var<'a>(vars: &'a Vars, key: &str) -> &'a str {
    vars.get(key).map_or("", String::as_str)
}

/// Does the agent's command identify a backend?
pub fn detect_backend(command: &str) -> AgentBackend {
    if command.contains("cursor-agent") {
        AgentBackend::CursorAgent
    } else if command.contains("buzz-agent") {
        AgentBackend::BuzzAgent
    } else if command.contains("codex-acp") {
        AgentBackend::CodexAcp
    } else if command.contains("claude-agent-acp") {
        AgentBackend::ClaudeAcp
    } else if command.contains("/omp") || command == "omp" {
        AgentBackend::Omp
    } else {
        AgentBackend::Unknown
    }
}

/// The model an agent runs.
pub fn model_from_vars(vars: &Vars) -> String {
    let backend = detect_backend(var(vars, "BUZZ_ACP_AGENT_COMMAND"));
    if backend == AgentBackend::BuzzAgent && var(vars, "BUZZ_AGENT_PROVIDER") == "openrouter" {
        for key in ["OPENROUTER_MODEL", "BUZZ_AGENT_MODEL", "OPENAI_COMPAT_MODEL"] {
            if !var(vars, key).is_empty() {
                return var(vars, key).to_string();
            }
        }
    }
    for key in ["BUZZ_ACP_MODEL", "OPENAI_COMPAT_MODEL"] {
        if !var(vars, key).is_empty() {
            return var(vars, key).to_string();
        }
    }
    let command = var(vars, "BUZZ_ACP_AGENT_COMMAND").trim();
    if !command.is_empty() {
        return Path::new(command)
            .file_name()
            .map_or_else(|| command.to_string(), |n| n.to_string_lossy().into_owned());
    }
    "unknown".to_string()
}

/// The env key that holds the model, if the model is editable.
pub fn model_key_for_vars(vars: &Vars) -> Option<&'static str> {
    match detect_backend(var(vars, "BUZZ_ACP_AGENT_COMMAND")) {
        AgentBackend::CursorAgent | AgentBackend::ClaudeAcp => Some("BUZZ_ACP_MODEL"),
        AgentBackend::CodexAcp => Some("CODEX_MODEL"),
        AgentBackend::Omp => (!var(vars, "BUZZ_ACP_MODEL").is_empty()).then_some("BUZZ_ACP_MODEL"),
        AgentBackend::BuzzAgent => Some(if var(vars, "BUZZ_AGENT_PROVIDER") == "openrouter" {
            "OPENROUTER_MODEL"
        } else {
            "OPENAI_COMPAT_MODEL"
        }),
        AgentBackend::Unknown => {
            if !var(vars, "BUZZ_ACP_MODEL").is_empty() {
                Some("BUZZ_ACP_MODEL")
            } else if !var(vars, "OPENAI_COMPAT_MODEL").is_empty() {
                Some("OPENAI_COMPAT_MODEL")
            } else {
                None
            }
        }
    }
}

/// buzz-agent's provider (`None` for other backends).
pub fn provider_from_vars(vars: &Vars) -> Option<BuzzAgentProvider> {
    if detect_backend(var(vars, "BUZZ_ACP_AGENT_COMMAND")) != AgentBackend::BuzzAgent {
        return None;
    }
    Some(if var(vars, "BUZZ_AGENT_PROVIDER").trim().eq_ignore_ascii_case("openrouter") {
        BuzzAgentProvider::Openrouter
    } else {
        BuzzAgentProvider::Local
    })
}

/// What the status shows of a provider config (never the key itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderPublicConfig {
    /// Provider.
    pub provider: BuzzAgentProvider,
    /// A key is set.
    pub has_api_key: bool,
    /// Base URL.
    pub base_url: String,
}

/// Public provider config for a buzz-agent env.
pub fn public_provider_config(vars: &Vars, config: &Config) -> Option<ProviderPublicConfig> {
    let provider = provider_from_vars(vars)?;
    let pick = |key: &str, fallback: &str| {
        let value = var(vars, key).trim();
        if value.is_empty() {
            fallback.to_string()
        } else {
            value.to_string()
        }
    };
    let base_url = match provider {
        BuzzAgentProvider::Openrouter => pick("OPENROUTER_BASE_URL", DEFAULT_OPENROUTER_BASE_URL),
        BuzzAgentProvider::Local => pick("OPENAI_COMPAT_BASE_URL", &config.openai_compat_base_url),
    };
    Some(ProviderPublicConfig { provider, has_api_key: !var(vars, "OPENROUTER_API_KEY").trim().is_empty(), base_url })
}

/// Response policy from the env file.
pub fn messaging_from_vars(vars: &Vars) -> (RespondTo, Vec<String>) {
    let raw = var(vars, "BUZZ_ACP_RESPOND_TO").trim();
    let respond_to = match if raw.is_empty() { "owner-only" } else { raw } {
        "allowlist" => RespondTo::Allowlist,
        "anyone" => RespondTo::Anyone,
        "nobody" => RespondTo::Nobody,
        _ => RespondTo::OwnerOnly,
    };
    let allowlist = var(vars, "BUZZ_ACP_RESPOND_TO_ALLOWLIST")
        .split(',')
        .map(|item| item.trim().to_lowercase())
        .filter(|item| is_hex64(item))
        .collect();
    (respond_to, allowlist)
}

/// `buzz-acp@<name>`.
pub fn unit_name(name: &str) -> String {
    format!("buzz-acp@{name}")
}

/// `buzz-isolated-<name>`: the sealed-container unit of an isolated agent.
pub fn isolated_unit_name(name: &str) -> String {
    format!("buzz-isolated-{name}")
}

/// An agent name as the env files spell it.
pub fn valid_agent_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Agent names from `buzz-acp-<name>.env` files, sorted. An unreadable
/// directory is an empty roster.
pub async fn list_agent_names(config: &Config) -> Vec<String> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^buzz-acp-([a-z][a-z0-9-]{0,31})\.env$").ok());
    let Some(re) = re else { return Vec::new() };
    let Ok(mut dir) = tokio::fs::read_dir(&config.agents_dir).await else {
        return Vec::new();
    };
    let mut names = Vec::new();
    while let Ok(Some(entry)) = dir.next_entry().await {
        let file = entry.file_name().to_string_lossy().into_owned();
        if let Some(caps) = re.captures(&file) {
            if let Some(name) = caps.get(1) {
                names.push(name.as_str().to_string());
            }
        }
    }
    names.sort();
    names
}

async fn read_agent_env(config: &Config, name: &str) -> Res<Vars> {
    let file = config.agents_dir.join(format!("buzz-acp-{name}.env"));
    match tokio::fs::read_to_string(&file).await {
        Ok(raw) => Ok(parse_env_file(&raw)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(Error::new(format!("unknown agent: {name}"))),
        Err(error) => Err(error.into()),
    }
}

fn pubkey_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The agent's public key: `BUZZ_ACP_PUBKEY`, else derived from
/// `BUZZ_PRIVATE_KEY`. Empty when neither is usable.
pub fn pubkey_for_agent(name: &str, vars: &Vars) -> String {
    let cached = pubkey_cache().lock().ok().and_then(|cache| cache.get(name).cloned());
    if let Some(pubkey) = cached {
        return pubkey;
    }
    let declared = var(vars, "BUZZ_ACP_PUBKEY");
    let pubkey = if is_hex64(declared) {
        declared.to_lowercase()
    } else {
        let secret = var(vars, "BUZZ_PRIVATE_KEY").trim();
        if secret.is_empty() {
            return String::new();
        }
        match nostr::Keys::parse(secret) {
            Ok(keys) => keys.public_key().to_hex(),
            Err(_) => return String::new(),
        }
    };
    if let Ok(mut cache) = pubkey_cache().lock() {
        cache.insert(name.to_string(), pubkey.clone());
    }
    pubkey
}

/// Local agents by pubkey: `true` when archived.
pub async fn agent_pubkey_flags(config: &Config) -> BTreeMap<String, bool> {
    let mut flags = BTreeMap::new();
    for name in list_agent_names(config).await {
        let Ok(vars) = read_agent_env(config, &name).await else {
            continue;
        };
        let pubkey = pubkey_for_agent(&name, &vars);
        if !pubkey.is_empty() {
            flags.insert(pubkey, var(&vars, ARCHIVED_KEY) == "true");
        }
    }
    flags
}

/// Labels of local agents by pubkey (display name, else agent name).
pub async fn agent_pubkey_labels(config: &Config) -> Labels {
    let mut labels = Labels::new();
    for name in list_agent_names(config).await {
        let Ok(vars) = read_agent_env(config, &name).await else {
            continue;
        };
        let pubkey = pubkey_for_agent(&name, &vars);
        if pubkey.is_empty() {
            continue;
        }
        let display = var(&vars, "BUZZ_ACP_DISPLAY_NAME");
        labels.insert(pubkey, if display.is_empty() { name } else { display.to_string() });
    }
    labels
}

/// First OpenRouter key found in any agent env file.
pub async fn read_openrouter_key(config: &Config) -> Option<String> {
    for name in list_agent_names(config).await {
        if let Ok(vars) = read_agent_env(config, &name).await {
            let key = var(&vars, "OPENROUTER_API_KEY");
            if !key.is_empty() {
                return Some(key.to_string());
            }
        }
    }
    None
}

const CODEX_EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];

fn quoted_top_level(preamble: &str, key: &str) -> Option<String> {
    let re = Regex::new(&format!(r#"(?m)^{key}\s*=\s*"([^"]*)""#)).ok()?;
    re.captures(preamble).and_then(|caps| caps.get(1)).map(|m| m.as_str().to_string())
}

/// `model[effort=…]` from a codex `config.toml` text, or `codex-acp`.
pub fn codex_model_id_from_toml(raw: &str) -> String {
    let section = Regex::new(r"(?m)^\[").ok().and_then(|re| re.find(raw)).map(|m| m.start());
    let preamble = &raw[..section.unwrap_or(raw.len())];
    let model = quoted_top_level(preamble, "model")
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let effort = quoted_top_level(preamble, "model_reasoning_effort")
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "medium".to_string());
    let effort = if CODEX_EFFORTS.contains(&effort.as_str()) { effort } else { "medium".to_string() };
    if model == "unknown" {
        return "codex-acp".to_string();
    }
    format!("{model}[effort={effort}]")
}

async fn read_codex_model_id(config: &Config, codex_home: &str) -> String {
    let home = if codex_home.trim().is_empty() {
        config.home.join(".codex")
    } else {
        std::path::PathBuf::from(codex_home.trim())
    };
    match tokio::fs::read_to_string(home.join("config.toml")).await {
        Ok(raw) => codex_model_id_from_toml(&raw),
        Err(_) => "codex-acp".to_string(),
    }
}

struct Info {
    name: String,
    archived: bool,
    display_name: String,
    pubkey: String,
    profile_name: Option<String>,
    backend: AgentBackend,
}

async fn load_agent_info(config: &Config, name: &str, profiles: &Labels) -> Res<(Info, Vars)> {
    let vars = read_agent_env(config, name).await?;
    let pubkey = pubkey_for_agent(name, &vars);
    let display = var(&vars, "BUZZ_ACP_DISPLAY_NAME");
    let info = Info {
        name: name.to_string(),
        archived: var(&vars, ARCHIVED_KEY) == "true",
        display_name: if display.is_empty() { name.to_string() } else { display.to_string() },
        profile_name: profiles.get(&pubkey).cloned(),
        pubkey,
        backend: detect_backend(var(&vars, "BUZZ_ACP_AGENT_COMMAND")),
    };
    Ok((info, vars))
}

struct UnitState {
    load_state: String,
    unit_file_state: String,
    active_state: String,
    sub_state: String,
    main_pid: Option<u32>,
}

impl UnitState {
    /// Installed and enabled (`enabled`, `enabled-runtime`).
    fn enabled(&self) -> bool {
        self.load_state == "loaded" && self.unit_file_state.starts_with("enabled")
    }

    /// Running or changing state.
    fn live(&self) -> bool {
        matches!(self.active_state.as_str(), "active" | "activating" | "reloading" | "deactivating")
    }
}

/// Parse `systemctl show` output.
fn parse_show(stdout: &str) -> UnitState {
    let mut props: HashMap<&str, &str> = HashMap::new();
    for line in stdout.split('\n') {
        if let Some((key, value)) = line.split_once('=') {
            props.insert(key, value.trim());
        }
    }
    let pid = props.get("MainPID").and_then(|raw| raw.parse::<u32>().ok()).filter(|pid| *pid > 0);
    UnitState {
        load_state: props.get("LoadState").map_or("unknown", |v| v).to_string(),
        unit_file_state: props.get("UnitFileState").map_or("", |v| v).to_string(),
        active_state: props.get("ActiveState").map_or("unknown", |v| v).to_string(),
        sub_state: props.get("SubState").map_or("unknown", |v| v).to_string(),
        main_pid: pid,
    }
}

/// The unit that actually runs agent `name`, and its state. The sealed
/// `buzz-isolated-<name>` unit wins when it is loaded and enabled or running
/// (its `buzz-acp@<name>` twin is then disabled); otherwise `buzz-acp@<name>`.
async fn resolve_unit(units: &dyn UnitControl, name: &str) -> (String, Result<UnitState, String>) {
    let isolated = isolated_unit_name(name);
    if let Ok(stdout) = units.show(&isolated).await {
        let shown = parse_show(&stdout);
        if shown.load_state == "loaded" && (shown.enabled() || shown.live()) {
            return (isolated, Ok(shown));
        }
    }
    let unit = unit_name(name);
    let shown = units.show(&unit).await.map(|stdout| parse_show(&stdout));
    (unit, shown)
}

async fn to_status(config: &Config, units: &dyn UnitControl, info: Info, vars: Option<Vars>) -> AgentStatus {
    let mut model = "unknown".to_string();
    let mut model_editable = false;
    let mut provider = None;
    let mut provider_editable = false;
    let mut has_api_key = false;
    let mut base_url = String::new();
    let (respond_to, respond_to_allowlist) = match &vars {
        Some(vars) => {
            model = model_from_vars(vars);
            model_editable = model_key_for_vars(vars).is_some();
            if info.backend == AgentBackend::CodexAcp {
                model = read_codex_model_id(config, var(vars, "CODEX_HOME")).await;
                model_editable = true;
            }
            if let Some(public) = public_provider_config(vars, config) {
                provider = Some(public.provider);
                provider_editable = true;
                has_api_key = public.has_api_key;
                base_url = public.base_url;
            }
            messaging_from_vars(vars)
        }
        None => (RespondTo::OwnerOnly, Vec::new()),
    };
    let (unit, shown) = resolve_unit(units, &info.name).await;
    let restartable = !info.archived && shown.as_ref().is_ok_and(UnitState::enabled);
    let (active_state, sub_state, main_pid) = match shown {
        Ok(shown) => (shown.active_state, shown.sub_state, shown.main_pid),
        Err(error) => ("error".to_string(), error, None),
    };
    AgentStatus {
        archived: info.archived,
        name: info.name,
        display_name: info.display_name,
        unit,
        restartable,
        pubkey: info.pubkey,
        profile_name: info.profile_name,
        backend: info.backend,
        is_active: active_state == "active",
        active_state,
        sub_state,
        main_pid,
        model,
        model_editable,
        provider,
        provider_editable,
        has_api_key,
        base_url,
        respond_to,
        respond_to_allowlist,
    }
}

fn sort_names(mut names: Vec<String>) -> Vec<String> {
    let rank = |name: &String| PREFERRED_ORDER.iter().position(|p| p == name);
    names.sort_by(|a, b| match (rank(a), rank(b)) {
        (None, None) => a.cmp(b),
        (ra, rb) => ra.unwrap_or(999).cmp(&rb.unwrap_or(999)),
    });
    names
}

/// The roster, in the preferred order.
pub async fn list_agent_statuses(
    relay: &dyn RelayData,
    config: &Config,
    units: &dyn UnitControl,
) -> Res<Vec<AgentStatus>> {
    let names = sort_names(list_agent_names(config).await);
    let profiles = parse_profile_labels(&relay.profile_rows().await?);
    let statuses = names.iter().map(|name| async {
        match load_agent_info(config, name, &profiles).await {
            Ok((info, vars)) => to_status(config, units, info, Some(vars)).await,
            Err(error) => AgentStatus {
                name: name.clone(),
                archived: false,
                display_name: name.clone(),
                unit: unit_name(name),
                restartable: false,
                pubkey: String::new(),
                profile_name: None,
                backend: AgentBackend::Unknown,
                active_state: "error".into(),
                sub_state: error.0,
                main_pid: None,
                is_active: false,
                model: "unknown".into(),
                model_editable: false,
                provider: None,
                provider_editable: false,
                has_api_key: false,
                base_url: String::new(),
                respond_to: RespondTo::OwnerOnly,
                respond_to_allowlist: Vec::new(),
            },
        }
    });
    Ok(futures_util::future::join_all(statuses).await)
}

/// Least time between two restarts of the same agent.
pub const RESTART_COOLDOWN_MS: i64 = 60_000;

/// Serializes agent restarts and remembers when each agent was last restarted.
#[derive(Debug, Default)]
pub struct RestartGate {
    last: tokio::sync::Mutex<HashMap<String, i64>>,
}

/// Restart agent `name` through its real unit. Every check runs before the
/// restart: the name, the roster, archived, restartable, one restart at a
/// time, and a per-agent cooldown. Returns the unit, or `(status, message)`.
pub async fn restart_agent(
    config: &Config,
    units: &dyn UnitControl,
    gate: &RestartGate,
    name: &str,
    now: i64,
) -> Result<String, (u16, String)> {
    if !valid_agent_name(name) {
        return Err((400, "invalid agent name".into()));
    }
    if !list_agent_names(config).await.iter().any(|known| known == name) {
        return Err((404, format!("unknown agent: {name}")));
    }
    let vars = read_agent_env(config, name).await.map_err(|error| (404, error.0))?;
    if var(&vars, ARCHIVED_KEY) == "true" {
        return Err((409, format!("{name} is archived")));
    }
    let Ok(mut last) = gate.last.try_lock() else {
        return Err((409, "another agent restart is still running".into()));
    };
    if let Some(at) = last.get(name) {
        if now - at < RESTART_COOLDOWN_MS {
            return Err((429, format!("{name} was restarted under a minute ago")));
        }
    }
    let (unit, shown) = resolve_unit(units, name).await;
    match shown {
        Ok(shown) if shown.enabled() => {}
        Ok(_) => return Err((409, format!("{name} is disabled; it cannot be restarted from Hive"))),
        Err(error) => return Err((500, error)),
    }
    last.insert(name.to_string(), now);
    units.restart(&unit).await.map_err(|error| (500, error))?;
    Ok(unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(text: &str) -> Vars {
        parse_env_file(text)
    }

    #[test]
    fn backends_models_and_editability() {
        let cursor = vars(
            "BUZZ_ACP_AGENT_COMMAND=/h/.local/bin/cursor-agent\nBUZZ_ACP_MODEL=grok-4.6[effort=high,fast=false]\n",
        );
        assert_eq!(detect_backend(var(&cursor, "BUZZ_ACP_AGENT_COMMAND")), AgentBackend::CursorAgent);
        assert_eq!(model_from_vars(&cursor), "grok-4.6[effort=high,fast=false]");
        assert_eq!(model_key_for_vars(&cursor), Some("BUZZ_ACP_MODEL"));
        let router = vars("BUZZ_ACP_AGENT_COMMAND=/h/buzz-agent\nBUZZ_AGENT_PROVIDER=openrouter\nOPENROUTER_MODEL=x/y:free\nBUZZ_ACP_MODEL=ignored\n");
        assert_eq!(model_from_vars(&router), "x/y:free");
        assert_eq!(model_key_for_vars(&router), Some("OPENROUTER_MODEL"));
        let bare = vars("BUZZ_ACP_AGENT_COMMAND=/opt/tool/runner\n");
        assert_eq!(model_from_vars(&bare), "runner");
        assert_eq!(model_key_for_vars(&bare), None);
        assert_eq!(model_from_vars(&vars("")), "unknown");
    }

    #[test]
    fn provider_config_never_exposes_the_key() {
        let config = Config::for_tests(std::path::PathBuf::from("/x"));
        let router = vars(
            "BUZZ_ACP_AGENT_COMMAND=buzz-agent\nBUZZ_AGENT_PROVIDER=openrouter\nOPENROUTER_API_KEY=sk-or-v1-secret\n",
        );
        let public = public_provider_config(&router, &config);
        let public = public.expect("public config");
        assert_eq!(public.provider, BuzzAgentProvider::Openrouter);
        assert!(public.has_api_key);
        assert_eq!(public.base_url, DEFAULT_OPENROUTER_BASE_URL);
        let local = vars("BUZZ_ACP_AGENT_COMMAND=buzz-agent\n");
        let local = public_provider_config(&local, &config).expect("local");
        assert_eq!(local.provider, BuzzAgentProvider::Local);
        assert_eq!(local.base_url, "http://llm.example.test/v1");
        assert!(public_provider_config(&vars("BUZZ_ACP_AGENT_COMMAND=cursor-agent\n"), &config).is_none());
    }

    #[test]
    fn messaging_defaults_and_allowlist_filtering() {
        let good = "ab".repeat(32);
        let env = vars(&format!(
            "BUZZ_ACP_RESPOND_TO=allowlist\nBUZZ_ACP_RESPOND_TO_ALLOWLIST={},bad,{}\n",
            good.to_uppercase(),
            "c".repeat(10)
        ));
        let (mode, list) = messaging_from_vars(&env);
        assert_eq!(mode, RespondTo::Allowlist);
        assert_eq!(list, vec![good]);
        assert_eq!(messaging_from_vars(&vars("BUZZ_ACP_RESPOND_TO=weird\n")).0, RespondTo::OwnerOnly);
        assert_eq!(messaging_from_vars(&vars("")).0, RespondTo::OwnerOnly);
    }

    #[test]
    fn agent_names_match_the_env_file_rule() {
        for good in ["sol", "claude-opus", "m5", "a"] {
            assert!(valid_agent_name(good), "{good}");
        }
        for bad in ["", "Sol", "5m", "-x", "a b", "a/b", "a.service", "buzz-acp@x", &"a".repeat(33)] {
            assert!(!valid_agent_name(bad), "{bad}");
        }
    }

    #[test]
    fn show_output_parses_with_unknown_fallbacks() {
        let shown = parse_show("ActiveState=active\nSubState=running\nMainPID=4242\n");
        assert_eq!(
            (shown.active_state.as_str(), shown.sub_state.as_str(), shown.main_pid),
            ("active", "running", Some(4242))
        );
        let down = parse_show("ActiveState=inactive\nMainPID=0\n");
        assert_eq!((down.sub_state.as_str(), down.main_pid), ("unknown", None));
    }

    #[test]
    fn codex_toml_model_and_effort() {
        assert_eq!(
            codex_model_id_from_toml(
                "model = \"gpt-x\"\nmodel_reasoning_effort = \"high\"\n[projects]\nmodel = \"no\"\n"
            ),
            "gpt-x[effort=high]"
        );
        assert_eq!(codex_model_id_from_toml("model = \"gpt-x\"\n"), "gpt-x[effort=medium]");
        assert_eq!(codex_model_id_from_toml("[a]\nmodel = \"gpt-x\"\n"), "codex-acp");
        assert_eq!(codex_model_id_from_toml("model_reasoning_effort = \"bogus\"\nmodel = \"m\"\n"), "m[effort=medium]");
    }

    #[test]
    fn agents_sort_preferred_first_then_alphabetical() {
        let names = ["zed", "fizz", "alpha", "codex", "honey"].map(String::from).to_vec();
        assert_eq!(sort_names(names), vec!["codex", "fizz", "honey", "alpha", "zed"]);
    }

    #[test]
    fn pubkey_derives_from_a_secret_without_exposing_it() {
        let secret = "0000000000000000000000000000000000000000000000000000000000000001";
        let derived = pubkey_for_agent("derive-test", &vars(&format!("BUZZ_PRIVATE_KEY={secret}\n")));
        assert_eq!(derived.len(), 64);
        assert_ne!(derived, secret);
        let declared = "ab".repeat(32);
        assert_eq!(
            pubkey_for_agent("declared-test", &vars(&format!("BUZZ_ACP_PUBKEY={}\n", declared.to_uppercase()))),
            declared
        );
        assert_eq!(pubkey_for_agent("none-test", &vars("")), "");
    }
}
